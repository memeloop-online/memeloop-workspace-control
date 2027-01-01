use std::{convert::Infallible, sync::Arc};

use axum::{
    Router,
    body::Body,
    http::{Request, Response, StatusCode},
};
use memeloop_workspace_control::{
    api::router,
    auth::{ApiKeyScope, Role},
    quota::QuotaResources,
    storage::Database,
};
use serde_json::{Value, json};
use tower::{ServiceExt, service_fn};
use uuid::Uuid;

use super::support::{Fixture, MEMBER, NAMESPACE, decode};

fn app(f: &Fixture, volume: &'static str, provisioner: &'static str, expandable: bool) -> Router {
    let ws = &f.workspace;
    let labels = json!({"workspace.memeloop.dev/owner-installation":"home-binding",
                        "workspace.memeloop.dev/workspace-id":ws.id});
    let (name, size) = if volume == "workspace-scratch" {
        (
            format!("w-{}-scratch", ws.short_id),
            ws.template.storage_policy.temporary_storage_gib,
        )
    } else {
        (
            format!("workspace-data-w-{}-0", ws.short_id),
            ws.template.resources.disk_gib,
        )
    };
    let pod = json!({
        "metadata":{"labels":labels},
        "spec":{"volumes":[{"name":volume,"persistentVolumeClaim":{"claimName":name}}],
                "containers":[{"name":"workspace","volumeMounts":[{"name":volume,"mountPath":"/data"}]}]}
    });
    let pvc = json!({
        "metadata":{"labels":labels,"name":name,"uid":"pvc-uid"},
        "spec":{"volumeName":"pv","storageClassName":"longhorn","volumeMode":"Filesystem",
                "resources":{"requests":{"storage":format!("{size}Gi")}}},
        "status":{"phase":"Bound","capacity":{"storage":format!("{size}Gi")}}
    });
    let service = service_fn(move |req: Request<kube::client::Body>| {
        assert_eq!(req.method(), "GET");
        let path = req.uri().path();
        let body = if path.contains("/pods/") {
            pod.clone()
        } else if path.ends_with("/storageclasses/longhorn") {
            json!({"provisioner":provisioner,"allowVolumeExpansion":expandable})
        } else {
            assert!(path.ends_with(&name));
            pvc.clone()
        };
        async move { Ok::<_, Infallible>(Response::new(Body::from(body.to_string()))) }
    });
    let mut state = f.state();
    state.set_kubernetes_client(kube::Client::new(service, NAMESPACE));
    router(Arc::new(state))
}

async fn growth(
    app: &Router,
    f: &Fixture,
    token: &str,
    volume: Option<&str>,
) -> (StatusCode, Value) {
    let path = format!("/api/v1/workspaces/{}/storage-growth", f.workspace.id);
    let request = if let Some(volume) = volume {
        Request::post(path)
            .header("content-type", "application/json")
            .header("idempotency-key", "test-storage-growth")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::from(
                json!({"volume":volume,"capacity_gib":150,
                "expected_generation":f.workspace.generation})
                .to_string(),
            ))
    } else {
        Request::get(path)
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
    };
    decode(app.clone().oneshot(request.unwrap()).await.unwrap()).await
}

async fn member_id(f: &Fixture) -> Uuid {
    f.database
        .authenticate(MEMBER)
        .await
        .unwrap()
        .unwrap()
        .user_id
}

async fn key(f: &Fixture, user: Uuid, scope: ApiKeyScope, templates: Option<Vec<Uuid>>) -> String {
    f.database
        .create_api_key(
            user,
            &format!("{scope:?}"),
            vec![scope],
            Some(f.now + 3600),
            templates,
            f.now,
        )
        .await
        .unwrap()
        .token
}

#[tokio::test]
async fn longhorn_home_growth_checks_owner_scopes_and_template_even_on_replay() {
    let mut f = Fixture::new().await;
    let member = member_id(&f).await;
    let admin = f.workspace.owner_id;
    let Database::Sqlite { pool, .. } = &f.database else {
        unreachable!()
    };
    sqlx::query("UPDATE workspaces SET owner_id = ?1 WHERE id = ?2")
        .bind(member.to_string())
        .bind(f.workspace.id.to_string())
        .execute(pool)
        .await
        .unwrap();
    f.ready().await;
    let home = Some("home");
    let api = app(&f, "workspace-data", "driver.longhorn.io", true);
    for action in [home, None] {
        assert_eq!(
            growth(&api, &f, MEMBER, action).await.0,
            StatusCode::FORBIDDEN
        );
    }
    f.database
        .upsert_membership(f.workspace.organization_id, member, Role::Member, f.now)
        .await
        .unwrap();
    let template = f.workspace.template_id.unwrap();
    let write = key(
        &f,
        member,
        ApiKeyScope::ChangeWorkspaceState,
        Some(vec![template]),
    )
    .await;
    let read = key(&f, member, ApiKeyScope::ReadWorkspace, Some(vec![template])).await;
    let wrong = key(
        &f,
        member,
        ApiKeyScope::ChangeWorkspaceState,
        Some(vec![Uuid::now_v7()]),
    )
    .await;
    for (driver, expandable) in [
        ("driver.longhorn.io", false),
        ("topolvm.io", false),
        ("offline.example.com", true),
    ] {
        let unsupported = app(&f, "workspace-data", driver, expandable);
        let denied = growth(&unsupported, &f, &write, home).await;
        assert_eq!(denied.0, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            denied.1["error"]["code"],
            "workspace_storage_growth_unavailable"
        );
        assert_eq!(
            growth(&unsupported, &f, &read, None).await,
            (StatusCode::OK, Value::Null)
        );
    }
    let accepted = growth(&api, &f, &write, home).await;
    assert_eq!(accepted.0, StatusCode::ACCEPTED);
    assert_eq!(accepted.1["requested_gib"], 150);
    assert_eq!(growth(&api, &f, MEMBER, home).await, accepted);
    assert_eq!(
        growth(&api, &f, &read, None).await,
        (StatusCode::OK, accepted.1)
    );
    assert_eq!(
        growth(&api, &f, &write, None).await.0,
        StatusCode::FORBIDDEN
    );
    for token in [&read, &wrong] {
        assert_eq!(growth(&api, &f, token, home).await.0, StatusCode::FORBIDDEN);
    }
    let wrong_read = key(
        &f,
        member,
        ApiKeyScope::ReadWorkspace,
        Some(vec![Uuid::now_v7()]),
    )
    .await;
    assert_eq!(
        growth(&api, &f, &wrong_read, None).await.0,
        StatusCode::FORBIDDEN
    );
    let admin_read = key(&f, admin, ApiKeyScope::ReadWorkspace, Some(vec![template])).await;
    assert_eq!(
        growth(&api, &f, &admin_read, None).await.1["volume"],
        "home"
    );
}

#[tokio::test]
async fn only_unrestricted_system_management_can_grow_read_or_replay_legacy_scratch() {
    let mut f = Fixture::new().await;
    f.ready().await;
    let member = member_id(&f).await;
    let org = f.workspace.organization_id;
    let api = app(&f, "workspace-scratch", "driver.longhorn.io", true);
    let scratch = Some("temporary_storage");
    let system = key(&f, f.workspace.owner_id, ApiKeyScope::ManageSystem, None).await;
    let accepted = growth(&api, &f, &system, scratch).await;
    assert_eq!(accepted.0, StatusCode::ACCEPTED);
    assert_eq!(
        growth(&api, &f, &system, None).await,
        (StatusCode::OK, accepted.1)
    );
    let restricted = key(
        &f,
        f.workspace.owner_id,
        ApiKeyScope::ManageSystem,
        Some(vec![f.workspace.template_id.unwrap()]),
    )
    .await;
    for action in [scratch, None] {
        assert_eq!(
            growth(&api, &f, &restricted, action).await.0,
            StatusCode::FORBIDDEN
        );
    }
    f.database
        .upsert_membership(org, member, Role::OrganizationAdmin, f.now)
        .await
        .unwrap();
    assert_eq!(
        growth(&api, &f, MEMBER, None).await,
        (StatusCode::OK, Value::Null)
    );
    assert_eq!(
        growth(&api, &f, MEMBER, scratch).await.0,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn organization_admin_growth_charges_owner_and_rechecks_role_on_replay() {
    let mut f = Fixture::new().await;
    f.ready().await;
    let member = member_id(&f).await;
    let org = f.workspace.organization_id;
    f.database
        .upsert_membership(org, member, Role::OrganizationAdmin, f.now)
        .await
        .unwrap();
    let api = app(&f, "workspace-data", "topolvm.io", true);
    let home = Some("home");
    let quota = |disk_gib| QuotaResources {
        disk_gib,
        ..QuotaResources::for_workspace(f.workspace.template.resources, 0)
    };
    f.database
        .set_user_quota(f.workspace.owner_id, quota(149), f.now)
        .await
        .unwrap();
    let denied = growth(&api, &f, MEMBER, home).await;
    assert_eq!(denied.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(denied.1["error"]["code"], "quota_exceeded");
    f.database
        .set_user_quota(f.workspace.owner_id, quota(150), f.now)
        .await
        .unwrap();
    assert_eq!(growth(&api, &f, MEMBER, home).await.0, StatusCode::ACCEPTED);
    assert_eq!(growth(&api, &f, MEMBER, None).await.1["volume"], "home");
    f.database
        .upsert_membership(org, member, Role::Member, f.now)
        .await
        .unwrap();
    for action in [home, None] {
        assert_eq!(
            growth(&api, &f, MEMBER, action).await.0,
            StatusCode::FORBIDDEN
        );
    }
}
