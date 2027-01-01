use super::*;
use crate::{
    auth::{ApiKeyScope, Role},
    storage::Membership,
    templates::WorkspaceTemplateSpec,
    workspaces::AccessMode,
};

#[test]
fn only_accept_bounded_snapshots() {
    let rows = parse("2048\t123\tnode (vitest 1)\n").unwrap();
    assert_eq!(rows[0].process.rss_bytes, 2 * 1024 * 1024);
    assert_eq!(rows[0].process.name, "node (vitest 1)");
    assert!(rows[0].process.termination_token.is_none());
    assert!(rows[0].target.is_none());
    assert!(parse("").is_none());
    assert!(parse("1\t2\tname\textra").is_none());
    assert!(parse(&"1\t2\tname\n".repeat(6)).is_none());
    assert!(parse("18446744073709551615\t2\tname").is_none());
}

#[tokio::test]
async fn hung_python_leaves_time_for_read_only_fallback() {
    // Start at the primary deadline so there is no six-second sleep in CI.
    let Snapshot { rows, reason, .. } = collect_sample(
        Instant::now() + FALLBACK_RESERVE,
        Some(std::future::pending()),
        async { Some("2048\t42\tnode\n".into()) },
    )
    .await
    .unwrap();
    assert_eq!(rows[0].process.pid, 42);
    assert!(rows[0].target.is_none());
    assert!(rows[0].process.termination_token.is_none());
    assert!(matches!(
        reason,
        Some(ProcessTerminationReason::FallbackSample)
    ));
}

#[tokio::test]
async fn shell_only_inspection_does_not_claim_a_failed_probe_or_fallback() {
    let sample = collect_sample(
        Instant::now() + SAMPLE_TIMEOUT,
        None::<std::future::Ready<Option<String>>>,
        async { Some("2048\t42\tnode\n".into()) },
    )
    .await
    .unwrap();
    assert!(sample.reason.is_none());
}

#[tokio::test]
async fn usable_python_sample_does_not_start_another_exec() {
    let sample = collect_sample(
        Instant::now() + SAMPLE_TIMEOUT,
        Some(async { Some(SAMPLE.into()) }),
        async { panic!("unexpected shell fallback") },
    )
    .await
    .unwrap();
    assert_eq!(sample.rows[1].target.as_ref().unwrap().pid, 42);
    assert!(sample.reason.is_none());
}

#[tokio::test]
async fn denied_signal_keeps_the_python_sample_and_only_a_known_reason() {
    let body = r#"{"rows":[{"pid":42,"name":"node","rss_bytes":8000}],"signal_denied":true}"#;
    let sample = collect_sample(
        Instant::now() + SAMPLE_TIMEOUT,
        Some(async { Some(body.into()) }),
        async { panic!("unexpected shell fallback") },
    )
    .await
    .unwrap();
    assert!(matches!(
        sample.reason,
        Some(ProcessTerminationReason::SignalDenied)
    ));
    assert_eq!(sample.rows[0].process.pid, 42);
    assert!(sample.rows[0].target.is_none());
    let unknown = body.replace(r#""signal_denied":true"#, r#""reason":"raw error""#);
    assert!(snapshot(&unknown).unwrap().reason.is_none());
}

fn workspace_fixture() -> Workspace {
    Workspace {
        id: Uuid::now_v7(),
        short_id: "test".into(),
        organization_id: Uuid::now_v7(),
        owner_id: Uuid::now_v7(),
        name: "test".into(),
        template_id: Some(Uuid::now_v7()),
        node_pool: "default".into(),
        node_name: None,
        runtime: Default::default(),
        home_volume_binding: None,
        scratch_volume_binding: None,
        template: WorkspaceTemplateSpec::standard(
            "workspace",
            AccessMode::Internal,
            Default::default(),
        ),
        state: WorkspaceState::Ready,
        generation: 1,
        created_at: 0,
        updated_at: 0,
    }
}

#[tokio::test]
async fn write_requires_scoped_owner_or_administrator_and_supported_workspace() {
    let mut workspace = workspace_fixture();
    let org = workspace.organization_id;
    let mut actor = Principal {
        user_id: workspace.owner_id,
        display_name: "member".into(),
        system_admin: false,
        memberships: vec![Membership {
            organization_id: org,
            role: Role::Member,
        }],
        api_key_scopes: vec![ApiKeyScope::ReadWorkspace, ApiKeyScope::ConnectWorkspace],
        api_key_expires_at: None,
        allowed_template_ids: None,
    };
    assert!(!can_offer_termination(false, &actor, &workspace));
    assert!(!may_terminate(false, &actor, &workspace));
    assert!(may_terminate(true, &actor, &workspace));
    actor.user_id = Uuid::now_v7();
    assert!(!may_terminate(true, &actor, &workspace));
    actor.memberships[0].role = Role::OrganizationAdmin;
    assert!(may_terminate(true, &actor, &workspace));
    actor.allowed_template_ids = Some(vec![Uuid::now_v7()]);
    assert!(!may_terminate(true, &actor, &workspace));
    actor.allowed_template_ids = Some(vec![workspace.template_id.unwrap()]);
    assert!(may_terminate(true, &actor, &workspace));
    for scope in [ApiKeyScope::ReadWorkspace, ApiKeyScope::ConnectWorkspace] {
        actor.api_key_scopes = vec![scope];
        assert!(!may_terminate(true, &actor, &workspace));
    }

    let service = tower::service_fn(|_: axum::http::Request<kube::client::Body>| async {
        Ok::<_, std::convert::Infallible>(axum::http::Response::new(axum::body::Body::empty()))
    });
    let client = Client::new(service, "default");
    assert!(!Inspector::new(client.clone(), "").supports(&workspace));
    let guarded = Inspector::guarded(client.clone());
    let inspector = Inspector::new(client, &pod_name(workspace.id));
    assert!(inspector.supports(&workspace));
    assert!(guarded.supports(&workspace));
    let another = workspace_fixture();
    assert!(!inspector.supports(&another));
    assert!(guarded.supports(&another));
    workspace.template.restricted_ssh = true;
    assert!(!inspector.supports(&workspace));
    assert!(!guarded.supports(&workspace));
    workspace.template.restricted_ssh = false;
    workspace.state = WorkspaceState::Stopped;
    assert!(!inspector.supports(&workspace));
    assert!(!guarded.supports(&workspace));
}

#[test]
fn same_pod_name_does_not_identify_a_container_instance() {
    use crate::kubernetes::WORKSPACE_ID_LABEL;
    use k8s_openapi::api::core::v1::{ContainerStatus, PodStatus};

    let id = Uuid::now_v7();
    let mut pod = Pod::default();
    pod.metadata.name = Some(pod_name(id));
    pod.metadata.labels = Some([(WORKSPACE_ID_LABEL.to_owned(), id.to_string())].into());
    let observed = |mut pod: Pod, uid: &str, container: &str| {
        pod.metadata.uid = Some(uid.into());
        pod.status = Some(PodStatus {
            phase: Some("Running".into()),
            container_statuses: Some(vec![ContainerStatus {
                name: "workspace".into(),
                ready: true,
                container_id: Some(container.into()),
                ..Default::default()
            }]),
            ..Default::default()
        });
        Container::from_pod(&pod, id)
    };
    let original = observed(pod.clone(), "pod-a", "container-a").unwrap();
    assert!(observed(pod.clone(), "pod-b", "container-a").unwrap() != original);
    assert!(observed(pod.clone(), "pod-a", "container-b").unwrap() != original);
    assert!(observed(pod, "pod-a", "").is_none());
}

async fn fixture_rows(inspector: &Inspector, id: Uuid, supervisor: &str) -> Vec<Sample> {
    let sample = python(SAMPLE_HELPER);
    timeout(Duration::from_secs(10), async {
        loop {
            let body = inspector.exec(id, &sample, None).await.unwrap();
            let rows = snapshot(&body).unwrap().rows;
            if rows
                .iter()
                .any(|row| row.process.pid == 1 && row.process.name == supervisor)
            {
                return rows;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("fixture supervisor did not reach the expected state")
}

fn fixture_child<'a>(rows: &'a [Sample], name: &str) -> &'a Target {
    let mut matching = rows.iter().filter(|row| row.process.name == name);
    let row = matching.next().expect("missing fixture child");
    assert!(matching.next().is_none());
    let target = row.target.as_ref().expect("child is not actionable");
    assert!(target.pid > 1 && target.pid == row.process.pid);
    target
}

#[tokio::test]
#[ignore = "tests/guarded-rescue/lab.sh supplies a disposable K3s service account"]
async fn guarded_connect_vectors() {
    use std::env::var;

    assert_eq!(var("CI").unwrap(), "true");
    assert_eq!(var("GITHUB_ACTIONS").unwrap(), "true");
    assert_eq!(var("RUNNER_ENVIRONMENT").unwrap(), "github-hosted");
    let nonce = var("MWC_GUARDED_CI_NONCE").unwrap();
    assert!(nonce.len() == 14 && nonce.bytes().all(|b| b.is_ascii_hexdigit()));
    let uid = var("MWC_GUARDED_CI_POD_UID").unwrap();
    // Use the real Inspector and WebSocket parameters, not commands copied out
    // of the policy. A single byte of drift must break this acceptance check.
    let path = std::env::var_os("MWC_GUARDED_CI_KUBECONFIG").unwrap();
    let config = kube::config::Kubeconfig::read_from(path).unwrap();
    let config = kube::Config::from_custom_kubeconfig(config, &Default::default())
        .await
        .unwrap();
    assert_eq!(config.cluster_url.host(), Some("127.0.0.1"));
    let inspector = Inspector::guarded(Client::try_from(config).unwrap());
    let id = Uuid::from_u128(0x8000_0000_0000_0042);
    let name = pod_name(id);
    assert_eq!(name, "w-8000000000000042-0");
    let pod = inspector.pods.get(&name).await.unwrap();
    assert_eq!(pod.metadata.uid.as_ref(), Some(&uid));
    assert_eq!(
        pod.metadata.labels.unwrap()["guarded-rescue"],
        format!("ci-{nonce}")
    );
    let rows = inspector.exec(id, &READ_ONLY, None).await.unwrap();
    assert!(parse(split_pressure(&rows).0).is_some());
    let before = fixture_rows(&inspector, id, &format!("p{nonce}")).await;
    let target = fixture_child(&before, &format!("t{nonce}"));
    let control = fixture_child(&before, &format!("c{nonce}"));
    assert_ne!(target.pid, control.pid);
    let stale = Target {
        pid: 1,
        identity: "not-a-sampled-identity".into(),
    };
    let terminate = python(TERMINATE_HELPER);
    let result = inspector.exec(id, &terminate, Some(&stale)).await;
    assert_eq!(result.as_deref(), Some("stale\n"));
    let result = inspector.exec(id, &terminate, Some(target)).await;
    assert_eq!(result.as_deref(), Some("sent\n"));

    // PID 1 changes its comm only after reaping the selected sleeper with SIGTERM.
    let after = fixture_rows(&inspector, id, &format!("d{nonce}")).await;
    assert!(after.iter().all(|row| row.process.pid != target.pid));
    let survivor = fixture_child(&after, &format!("c{nonce}"));
    assert_eq!(survivor.pid, control.pid);
    assert!(survivor.identity == control.identity);
    let replay = inspector.exec(id, &terminate, Some(target)).await;
    assert_eq!(replay.as_deref(), Some("stale\n"));
    let pod = inspector.pods.get(&name).await.unwrap();
    assert_eq!(pod.metadata.uid.as_ref(), Some(&uid));
}

const SAMPLE: &str = r#"{"rows":[{"pid":1,"name":"sshd","rss_bytes":9000,"termination_token":"fake"},
    {"pid":42,"name":"node","rss_bytes":8000,"target":{"pid":42,"identity":"a"}},
    {"pid":43,"name":"cargo","rss_bytes":7000,"target":{"pid":43,"identity":"b"}}]}"#;

const PSI: &str = "some avg10=100.00 avg60=2.50 avg300=0.01 total=1234567\n\
                   full avg10=13.25 avg60=1.00 avg300=0.00 total=123\n";
const EXTENDED_PSI: &str = "full avg300=0 avg10=13.250 extra=42 avg60=1\n\
                            other avg10=12\n\
                            some avg60=2.5 total=unused avg300=1e-2 avg10=100\n";

#[cfg(target_os = "linux")]
#[test]
fn helpers_only_read_pressure_at_the_container_cgroup_root() {
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, data: &str| std::fs::write(dir.path().join(name), data).unwrap();
    write("status", "Name:\tnode\nPid:\t42\nVmRSS:\t2048 kB\n");
    let shell = READ_ONLY[2].replace("/proc/[0-9]*/status", "status");
    let python = format!("__name__ = 'fixture'\n{SAMPLE_HELPER}\nprint_pressure()");
    let run = |expected: &str| {
        for (program, script, rows) in [
            ("/bin/sh", &shell, "2048\t42\tnode\n"),
            ("python3", &python, ""),
        ] {
            let script = script
                .replace("/proc/self/cgroup", "cgroup")
                .replace("/proc/self/mountinfo", "mountinfo")
                .replace("getline line < psi", "getline line < \"io.pressure\"")
                .replace(
                    "read(\"/sys/fs/cgroup/io.pressure\")",
                    "read(\"io.pressure\")",
                );
            let output = std::process::Command::new(program)
                .current_dir(dir.path())
                .args(["-c", &script])
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            assert_eq!(output.stdout, format!("{rows}{expected}").as_bytes());
        }
    };
    let mount = "21 20 0:26 / /sys/fs/cgroup ro shared:3 - cgroup2 cgroup rw\n";
    write("cgroup", "0::/\n");
    write("io.pressure", PSI);
    run(""); // No mountinfo.
    for mismatch in [
        mount.replace(" / /sys", " /.. /sys"),
        mount.replace("cgroup2", "tmpfs"),
        mount.replace("/sys/fs/cgroup", "/other"),
        format!(
            "{mount}22 21 0:26 /io.pressure /sys/fs/cgroup/io.pressure ro - cgroup2 cgroup rw\n"
        ),
    ] {
        write("mountinfo", &mismatch);
        run("");
    }
    write("mountinfo", mount);
    run(&format!("psi\t{PSI}"));
    std::fs::remove_file(dir.path().join("io.pressure")).unwrap();
    run("");
    write("io.pressure", EXTENDED_PSI);
    run(&format!("psi\t{EXTENDED_PSI}"));
    write("cgroup", "0::/kubepods/pod/container\n");
    run("");
}

#[tokio::test]
async fn both_collectors_report_only_the_six_wait_percentages() {
    let primary = snapshot(&format!("{SAMPLE}\npsi\t{PSI}")).unwrap();
    let fallback = collect_sample(
        Instant::now() + SAMPLE_TIMEOUT,
        Some(async { None }),
        async { Some(format!("2048\t42\tnode\npsi\t{EXTENDED_PSI}")) },
    )
    .await
    .unwrap();
    assert!(matches!(
        fallback.reason,
        Some(ProcessTerminationReason::FallbackSample)
    ));
    for pressure in [primary.io_pressure, fallback.io_pressure] {
        assert_eq!(
            serde_json::to_value(pressure).unwrap(),
            serde_json::json!({
                "some": {"avg10":100.0,"avg60":2.5,"avg300":0.01},
                "full": {"avg10":13.25,"avg60":1.0,"avg300":0.0}
            })
        );
    }
}

#[tokio::test]
async fn invalid_pressure_never_changes_process_results_or_triggers_fallback() {
    for raw in [
        String::new(),
        PSI.lines().next().unwrap().to_owned(),
        PSI.replace("full", "some"),
        PSI.replace("avg60", "avg10"),
        PSI.replace("100.00", "100.01"),
        PSI.replace("13.25", "-1.00"),
        PSI.replace("0.01", "NaN"),
        PSI.replace("avg60=1.00", ""),
        PSI.replace("avg300=0.00", "avg300=invalid"),
    ] {
        let sample = collect_sample(
            Instant::now() + SAMPLE_TIMEOUT,
            Some(async { Some(format!("{SAMPLE}\npsi\t{raw}")) }),
            async { panic!("invalid PSI must not retry exec") },
        )
        .await
        .unwrap();
        assert!(sample.io_pressure.is_none());
        assert!(sample.reason.is_none());
        assert_eq!(sample.rows[1].target.as_ref().unwrap().pid, 42);
        let shell = collect_sample(
            Instant::now() + SAMPLE_TIMEOUT,
            None::<std::future::Ready<Option<String>>>,
            async { Some(format!("2048\t42\tnode\npsi\t{raw}")) },
        )
        .await
        .unwrap();
        assert!(shell.io_pressure.is_none());
        assert!(shell.reason.is_none());
        assert_eq!(shell.rows[0].process.pid, 42);
    }
}

#[tokio::test]
async fn failed_ticket_write_keeps_the_original_sample_read_only() {
    // No schema: the optional write fails, but no second exec is needed.
    let db = Database::connect("sqlite::memory:", "no-tickets".parse().unwrap())
        .await
        .unwrap();
    let w = workspace_fixture();
    let sample = snapshot(SAMPLE).unwrap();
    let rows = issue_tokens(Container("c".into()), sample.rows, async |selections| {
        let result = db
            .issue_process_tickets(&w, w.owner_id, selections, unix_timestamp())
            .await;
        assert!(result.is_err());
        bounded_ticket_write(std::future::ready(result)).await
    })
    .await;
    assert!(sample.reason.is_none());
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[1].pid, 42);
    assert!(rows.iter().all(|r| r.termination_token.is_none()));
}

#[tokio::test]
async fn stalled_ticket_write_keeps_the_sample_read_only() {
    let mut attempted = false;
    let sample = snapshot(SAMPLE).unwrap();
    let rows = issue_tokens(Container("c".into()), sample.rows, async |selections| {
        assert_eq!(selections.len(), 2);
        attempted = true;
        bounded_ticket_write(std::future::pending()).await
    })
    .await;
    assert!(attempted);
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[1].pid, 42);
    assert!(rows.iter().all(|r| r.termination_token.is_none()));
}

#[test]
fn only_an_explicit_acknowledgement_confirms_delivery() {
    assert!(delivery(Some("sent\n")).is_ok());
    assert!(matches!(delivery(Some("stale\n")), Err(Stale)));
    for result in [None, Some(""), Some("sent\nsent\n")] {
        assert!(matches!(delivery(result), Err(Unavailable)));
    }
}

async fn exercise_replicas(url: &str) {
    let first = Database::connect(url, "tickets".parse().unwrap())
        .await
        .unwrap();
    first.migrate().await.unwrap();
    let second = Database::connect(url, "tickets".parse().unwrap())
        .await
        .unwrap();
    let w = workspace_fixture();
    let user = w.owner_id;
    let container = Container("container".into());
    let sample = snapshot(SAMPLE).unwrap();
    // Exercise the real commit across replicas, independent of the UI latency budget.
    let rows = issue_tokens(container.clone(), sample.rows, async |selections| {
        let tokens = first
            .issue_process_tickets(&w, user, selections, unix_timestamp())
            .await
            .unwrap();
        assert_eq!(tokens.len(), 2);
        bounded_ticket_write(std::future::ready(Ok(tokens))).await
    })
    .await;
    assert!(rows[0].termination_token.is_none());
    let token = rows[1].termination_token.as_deref().unwrap();
    let other = rows[2].termination_token.as_deref().unwrap();
    let now = unix_timestamp();
    let shell = second
        .consume_web_shell_ticket(token, w.id, now)
        .await
        .unwrap();
    assert!(shell.is_none());
    let forged = format!("{token}x");
    assert!(consume(&second, &forged, user, w.id).await.is_err());
    for (actor, id) in [(Uuid::now_v7(), w.id), (user, Uuid::now_v7())] {
        assert!(matches!(
            consume(&second, token, actor, id).await,
            Err(Stale)
        ));
    }
    let selection = consume(&second, token, user, w.id).await.unwrap();
    assert!(selection.container == container);
    assert_eq!(selection.target.pid, 42);
    assert!(matches!(
        consume(&first, token, user, w.id).await,
        Err(Stale)
    ));
    let (a, b) = tokio::join!(
        consume(&first, other, user, w.id),
        consume(&second, other, user, w.id)
    );
    assert!(matches!((a, b), (Ok(_), Err(Stale)) | (Err(Stale), Ok(_))));

    let shell = first
        .issue_web_shell_ticket(w.organization_id, w.id, user, now, 60)
        .await
        .unwrap();
    assert!(matches!(
        consume(&second, &shell.ticket, user, w.id).await,
        Err(Stale)
    ));
    let identity = second
        .consume_web_shell_ticket(&shell.ticket, w.id, now)
        .await
        .unwrap();
    assert_eq!(identity.unwrap().user_id, user);
    let batch = ["selection".to_owned()];
    let expired = first
        .issue_process_tickets(&w, user, &batch, now)
        .await
        .unwrap();
    let expired_token = &expired[0];
    let redeem = |time| second.consume_process_ticket(expired_token, user, w.id, time);
    assert!(!redeem(now + 60).await.unwrap());
    first
        .issue_process_tickets(&w, user, &batch, now + 60)
        .await
        .unwrap();
    // Even an earlier clock cannot find the physically removed expired row.
    assert!(!redeem(now).await.unwrap());
}

#[tokio::test]
async fn sqlite_process_tickets_cross_replicas() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("tickets.db");
    let url = format!("sqlite://{}?mode=rwc", path.display());
    exercise_replicas(&url).await;
}

#[tokio::test]
async fn postgres_process_tickets_cross_replicas() {
    let Ok(url) = std::env::var("MWC_TEST_POSTGRES_URL") else {
        return;
    };
    let admin = sqlx::PgPool::connect(&url).await.unwrap();
    let schema = format!("mwc_tickets_{}", Uuid::now_v7().simple());
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await
        .unwrap();
    let mut scoped = url::Url::parse(&url).unwrap();
    scoped
        .query_pairs_mut()
        .append_pair("options", &format!("-c search_path={schema}"));
    exercise_replicas(scoped.as_str()).await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&admin)
        .await
        .unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn helper_pins_before_rechecking_and_never_signals_a_replacement() {
    let checks = r#"
assert 'can_signal_child' not in globals()
import hashlib
from unittest.mock import Mock
calls = []
os.getpid = lambda: 777
os.pidfd_open = lambda pid: calls.append(('open', pid)) or 33
os.close = lambda fd: calls.append(('close', fd))
signal.pidfd_send_signal = Mock()
instance = lambda: ['boot', 9, 10]
uids = b'1000 1000 1000 1000'
def read(path, limit=-1):
    calls.append(('read', path))
    if path.endswith('/status'):
        return b'Uid:\t' + uids + b'\nVmRSS:\t2048 kB\n'
    if path.endswith('/cmdline'):
        assert limit == 4096
        if cmdline is None:
            raise PermissionError
        return cmdline[:limit]
    return b'42 (node ) x) S ' + b'0 ' * 18 + b'99 0'
row = inspect(42, 1000, instance(), 100)
target = row['target']
identity = [1000, b'node ) x'.hex(), 99, instance()]
assert target['identity'] == hashlib.sha256(json.dumps(identity).encode()).hexdigest()
assert row['name'] == 'node ) x' and stat(42)[1] == 99
assert 'target' not in inspect(42, 1000, instance(), 99)
assert 'target' not in inspect(1, 1000, instance(), 100)
assert 'target' not in inspect(777, 1000, instance(), 100)
original_stat = stat
for comm, start, ns, init in [(b'other', 99, 9, 10), (b'node ) x', 98, 9, 10),
                               (b'node ) x', 99, 8, 10), (b'node ) x', 99, 9, 8)]:
    stat = lambda pid: (comm, start)
    instance = lambda: ['boot', ns, init]
    calls.clear()
    assert terminate(1000, target) == 'stale'
    assert calls[0] == ('open', 42) and calls[-1] == ('close', 33)
stat = original_stat
instance = lambda: ['boot', 9, 10]
for i in range(3):
    fields = [b'1000'] * 4
    fields[i] = b'0'
    uids = b' '.join(fields)
    assert terminate(1000, target) == 'stale'
uids = b'1000 1000 1000 1000'
signal.pidfd_send_signal.assert_not_called()
assert terminate(1000, target) == 'sent'
signal.pidfd_send_signal.assert_called_once_with(33, signal.SIGTERM)
os.pidfd_open = Mock(side_effect=ProcessLookupError)
assert terminate(1000, target) == 'stale'
signal.pidfd_send_signal.assert_called_once()
stat = lambda pid: (b'sshd-session', 99)
assert 'target' not in inspect(42, 1000, instance(), 100)
stat = lambda pid: ('编译'.encode() + b'\xe4', 99)
row = inspect(42, 1000, instance(), 100)
stat = lambda pid: ('编译'.encode() + b'\xe5', 99)
other = inspect(42, 1000, instance(), 100)
assert row['name'] == other['name'] and row['target'] != other['target']

stat = lambda pid: (b'MainThread', 99)
cmdline = b'/usr/bin/node\0/private/project/node_modules/.bin/tsc\0--token=private\0'
compiler = inspect(42, 1000, instance(), 100)
assert compiler['name'] == 'tsc' and 'private' not in json.dumps(compiler)
os.pidfd_open = Mock(return_value=33)
signal.pidfd_send_signal.reset_mock()
cmdline = b'/usr/bin/node\0/private/project/node_modules/.bin/tsc\0--noEmit\0'
assert terminate(1000, compiler['target']) == 'sent'
signal.pidfd_send_signal.assert_called_once_with(33, signal.SIGTERM)
signal.pidfd_send_signal.reset_mock()
for cmdline in (b'node\0/private/build.js\0tsc\0', b'python\0/private/tsc\0',
                b'node\0--require=/private/tsc\0', b'node\0/private/tsc',
                b'node\0' + b'x' * 4096 + b'/tsc\0', None):
    row = inspect(42, 1000, instance(), 100)
    assert row['name'] == 'MainThread' and 'private' not in json.dumps(row)
    assert 'target' in row and terminate(1000, compiler['target']) == 'stale'
cmdline = b'node\0/private/typescript/lib/tsc.js\0'
stat = lambda pid: (b'node', 99)
assert inspect(42, 1000, instance(), 100)['name'] == 'tsc'
assert terminate(1000, compiler['target']) == 'stale'  # same label, different comm
signal.pidfd_send_signal.assert_not_called()
uids = b'1000 1000 0 1000'
calls.clear()
assert 'target' not in inspect(42, 1000, instance(), 100)
assert ('read', '/proc/42/cmdline') not in calls
"#;
    run_helper_checks(TERMINATE_HELPER, checks);
}

#[cfg(target_os = "linux")]
#[test]
fn only_probe_actionable_top_five_and_require_confirmed_sigterm() {
    run_helper_checks(
        SAMPLE_HELPER,
        r#"
from contextlib import nullcontext
from types import SimpleNamespace
from unittest.mock import Mock
instance = lambda: ['boot', 9, 10]
os.getpid = lambda: 777
entries = ['self', '777', '9', '8', '7', '6', '5', '4', '3', '2']
os.scandir = lambda path: nullcontext(SimpleNamespace(name=n, path=path+'/'+n) for n in entries)
eligible = {7}
details = []
def read(path, limit=-1):
    pid = int(path.split('/')[2])
    assert pid != 777
    if path.endswith('/statm'):
        if pid == 9:
            raise FileNotFoundError
        if pid == 8:
            return b''
        return b'1000 %d 0' % (100 - pid)
    assert path.endswith('/status') and pid != 7
    details.append(pid)
    uid = b'1000' if pid in eligible else b'0'
    return b'Uid:\t' + b' '.join([uid] * 4) + b'\nVmRSS:\t%d kB\n' % (100 - pid)
stat = lambda pid: (b'job', 1)

os.fork = Mock(return_value=888)
os.pidfd_open = Mock(return_value=33)
os.close = Mock()
os.waitpid = Mock(return_value=(888, 0))
signal.pidfd_send_signal = Mock()
readonly = sample(1000)
assert 'signal_denied' not in readonly
assert [r['pid'] for r in readonly['rows']] == [2, 3, 4, 5, 6]
assert details == [2, 3, 4, 5, 6] and readonly['rows'][0]['rss_bytes'] == 98 * 1024
os.fork.assert_not_called()
os.pidfd_open.assert_not_called()
eligible.update([2, 4])
signal.pidfd_send_signal.side_effect = PermissionError(13, 'Permission denied')
assert sample(1000) == dict(readonly, signal_denied=True)
os.fork.assert_called_once()
os.pidfd_open.assert_called_once_with(888)
signal.pidfd_send_signal.assert_called_once_with(33, signal.SIGTERM)
os.close.assert_called_once_with(33)
os.waitpid.assert_called_once_with(888, os.WNOHANG)

signal.pidfd_send_signal.side_effect = ProcessLookupError
assert sample(1000) == readonly
signal.pidfd_send_signal.side_effect = None
assert sample(1000) == readonly  # natural exit, even though send succeeded
os.waitpid.return_value = (888, signal.SIGTERM)
confirmed = sample(1000)
assert 'signal_denied' not in confirmed
assert [r['pid'] for r in confirmed['rows'] if 'target' in r] == [2, 4]
os.waitpid.reset_mock()
os.pidfd_open.side_effect = PermissionError
assert sample(1000) == readonly
os.waitpid.assert_called_once_with(888, os.WNOHANG)
os.pidfd_open.side_effect = None
os.waitpid.return_value = (0, 0)
time.monotonic = Mock(side_effect=[0, 1])
assert sample(1000) == readonly
os.fork.side_effect = BlockingIOError
assert sample(1000) == readonly
"#,
    );
}

#[cfg(target_os = "linux")]
fn run_helper_checks(helper: &str, checks: &str) {
    let script = format!("__name__ = 'helper_test'\n{helper}\n{checks}");
    let status = std::process::Command::new("python3")
        .args(["-I", "-S", "-B", "-c", &script])
        .status()
        .unwrap();
    assert!(status.success());
}
