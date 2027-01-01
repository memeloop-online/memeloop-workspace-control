#[allow(dead_code)]
#[path = "support/home_pvc.rs"]
mod support;

use std::{convert::Infallible, sync::Arc};

use axum::{
    Router,
    body::Body,
    http::{Request, Response, StatusCode},
};
use memeloop_workspace_control::{
    api::router,
    storage::{Database, PutNodePool},
    templates::WorkspaceTemplateDocument,
    workspaces::ResolvedPlacement,
};
use serde_json::{Value, json};
use support::{ADMIN, Fixture, MEMBER, NAMESPACE, decode};
use tower::{ServiceExt, service_fn};

fn app(fixture: &Fixture, hostname: &'static str) -> Router {
    let id = fixture.workspace.id;
    let pod_path = format!(
        "/api/v1/namespaces/{NAMESPACE}/pods/w-{}-0",
        fixture.workspace.short_id
    );
    let service = service_fn(move |request: Request<kube::client::Body>| {
        assert_eq!(request.method(), "GET");
        let body = match request.uri().path() {
            path if path == pod_path => json!({
                "apiVersion":"v1","kind":"Pod",
                "metadata":{"labels":{"workspace.memeloop.dev/workspace-id":id,
                    "workspace.memeloop.dev/owner-installation":"home-binding"}},
                "spec":{"nodeName":"worker","containers":[]},
                "status":{"phase":"Running","conditions":[{"type":"Ready","status":"True"}]}
            }),
            "/api/v1/nodes/worker" => json!({
                "apiVersion":"v1","kind":"Node",
                "metadata":{"labels":{"kubernetes.io/hostname":hostname}}
            }),
            path => panic!("unexpected Kubernetes request: {path}"),
        };
        async move {
            Ok::<_, Infallible>(
                Response::builder()
                    .header("Content-Type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
        }
    });
    let mut state = fixture.state();
    state.set_kubernetes_client(kube::Client::new(service, NAMESPACE));
    router(Arc::new(state))
}

#[tokio::test]
async fn ready_rebind_keeps_home_and_workload_and_records_one_audited_edit() {
    let mut fixture = Fixture::new().await;
    let (status, _) = support::put(
        fixture.app(fixture.claim(), vec![], vec![]),
        &fixture.workspace,
        ADMIN,
        fixture.input(),
        "bind-home",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    fixture.ready().await;
    let db = &fixture.database;
    let before = &fixture.workspace;
    db.put_node_pool(
        "unified",
        &PutNodePool {
            display_name: "Unified".into(),
            enabled: true,
            placement: ResolvedPlacement {
                required_hosts: vec!["node-a".into(), "node-b".into()],
                ..Default::default()
            },
        },
        fixture.now,
    )
    .await
    .unwrap();
    let template = db
        .get_workspace_template(before.template_id.unwrap())
        .await
        .unwrap();
    let mut document = WorkspaceTemplateDocument::parse(&template.yaml).unwrap();
    document
        .spec
        .placement
        .allowed_node_pools
        .push("unified".into());
    document.spec.resources.memory_mib *= 2;
    db.replace_workspace_template(
        template.id,
        &template.yaml,
        &document.to_yaml().unwrap(),
        true,
        fixture.now,
    )
    .await
    .unwrap();

    let send = |app: Router, token: &str, key: &str, input: Value| {
        let request = Request::builder()
            .method("PUT")
            .uri(format!("/api/v1/workspaces/{}/placement", before.id))
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json")
            .header("Idempotency-Key", key)
            .body(Body::from(input.to_string()))
            .unwrap();
        async move { decode(app.oneshot(request).await.unwrap()).await }
    };
    let input = json!({"node_pool":"unified","expected_generation":before.generation});
    let valid = app(&fixture, "node-a");
    assert_eq!(
        send(valid.clone(), MEMBER, "member", input.clone()).await.0,
        StatusCode::FORBIDDEN
    );
    let mut pin = input.clone();
    pin["node_name"] = "node-a".into();
    assert_eq!(
        send(valid.clone(), ADMIN, "pin", pin).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        send(app(&fixture, "outside"), ADMIN, "live", input.clone())
            .await
            .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(&db.get_workspace(before.id).await.unwrap(), before);
    let result = send(valid.clone(), ADMIN, "live", input.clone()).await;
    assert_eq!(result.0, StatusCode::OK, "{:?}", result.1);
    assert_eq!(
        send(valid.clone(), ADMIN, "live", input.clone()).await,
        result
    );
    assert_eq!(
        send(valid, ADMIN, "stale", input).await.0,
        StatusCode::CONFLICT
    );

    let after = db.get_workspace(before.id).await.unwrap();
    let mut expected = before.clone();
    expected.node_pool = "unified".into();
    expected.template.placement = document.spec.placement;
    expected.generation += 1;
    expected.updated_at = after.updated_at;
    assert_eq!(after, expected);
    assert_eq!(after.home_volume_binding, Some(fixture.binding()));
    let Database::Sqlite { pool, .. } = db else {
        unreachable!()
    };
    let jobs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE workspace_id = ?1 AND kind = 'reconcile_workspace' AND status <> 'completed'")
        .bind(before.id.to_string()).fetch_one(pool).await.unwrap();
    let audits: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE workspace_id = ?1 AND action = 'workspace.placement_updated' AND actor_user_id = ?2")
        .bind(before.id.to_string()).bind(before.owner_id.to_string()).fetch_one(pool).await.unwrap();
    let events = db
        .list_events(before.organization_id, Some(before.id), 20)
        .await
        .unwrap();
    assert_eq!((jobs, audits), (0, 1));
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == "workspace.placement_updated")
            .count(),
        1
    );
}
