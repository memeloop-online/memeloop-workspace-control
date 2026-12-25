use std::{collections::BTreeMap, sync::Arc};

use axum::{
    Json,
    extract::{Path, State},
    http::HeaderMap,
};
use serde::Serialize;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::{auth::Permission, quota::QuotaResources};

use super::{ApiError, AppState, auth::principal};

#[derive(Debug, Serialize, ToSchema)]
pub(super) struct OrganizationUsageSummary {
    total_count: u64,
    requested: QuotaResources,
    temporary_requested_gib: u64,
    state_counts: BTreeMap<String, u64>,
    actual: ActualUsage,
    observed_at: Option<i64>,
    availability: UsageAvailability,
    coverage: UsageCoverage,
}

#[derive(Debug, Serialize, ToSchema)]
struct ActualUsage {
    cpu_millis: Option<u64>,
    memory_mib: Option<u64>,
    /// Total Home usage, null unless every visible workspace was observed.
    disk_bytes: Option<u64>,
    temporary_bytes: Option<u64>,
}

#[derive(Debug, Serialize, ToSchema)]
struct UsageAvailability {
    cpu: Availability,
    memory: Availability,
    disk: Availability,
    temporary: Availability,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
enum Availability {
    Available,
    Unavailable,
    Unknown,
}

#[derive(Debug, Serialize, ToSchema)]
struct UsageCoverage {
    /// All coverage fields are scoped to the authenticated key's visible templates.
    total_workspaces: u64,
    eligible_workspaces: u64,
    /// Home bytes observed on current workspace Pod mounts, even for partial coverage.
    /// Null when no usable measurement is available.
    observed_disk_bytes: Option<u64>,
    /// Workspaces with a Home usage sample, out of total_workspaces.
    /// Zero means no samples; null means the count could not be established.
    observed_disk_workspaces: Option<u64>,
    template_label_coverage: TemplateLabelCoverage,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
enum TemplateLabelCoverage {
    Complete,
    Incomplete,
}

#[utoipa::path(
    get,
    path = "/api/v1/organizations/{organization_id}/usage-summary",
    params(("organization_id" = Uuid, Path)),
    responses(
        (status = 200, body = OrganizationUsageSummary),
        (status = 401, body = super::ErrorEnvelope),
        (status = 403, body = super::ErrorEnvelope)
    )
)]
pub(super) async fn get(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(organization_id): Path<Uuid>,
) -> Result<Json<OrganizationUsageSummary>, ApiError> {
    let actor = principal(&state, &headers).await?;
    if !actor.allows(Permission::ReadWorkspace, organization_id) {
        return Err(ApiError::Forbidden);
    }
    let summary = state
        .database
        .workspace_usage_summary(organization_id, actor.allowed_template_ids.as_deref())
        .await?;
    let metrics = state
        .organization_metrics
        .fetch(
            state.config.prometheus_url.as_ref(),
            state.config.installation_id.as_str(),
            organization_id,
            actor.allowed_template_ids.as_deref(),
            summary.active_count,
            summary.total_count,
            &state.observability,
        )
        .await;
    let availability = |value: Option<u64>| {
        if value.is_some() {
            Availability::Available
        } else if !metrics.template_labels_complete {
            Availability::Unknown
        } else {
            Availability::Unavailable
        }
    };
    let temporary_availability = if metrics.temporary_bytes.is_some() {
        Availability::Available
    } else if metrics.temporary_storage_complete {
        Availability::Unavailable
    } else {
        Availability::Unknown
    };
    Ok(Json(OrganizationUsageSummary {
        total_count: summary.total_count,
        requested: summary.requested,
        temporary_requested_gib: summary.requested.temporary_storage_gib,
        state_counts: summary.state_counts,
        actual: ActualUsage {
            cpu_millis: metrics.cpu_millis,
            memory_mib: metrics.memory_mib,
            disk_bytes: metrics.disk_bytes,
            temporary_bytes: metrics.temporary_bytes,
        },
        observed_at: metrics.observed_at,
        availability: UsageAvailability {
            cpu: availability(metrics.cpu_millis),
            memory: availability(metrics.memory_mib),
            disk: match metrics.observed_disk_workspaces {
                Some(count) if count < summary.total_count => Availability::Unknown,
                _ => availability(metrics.disk_bytes),
            },
            temporary: temporary_availability,
        },
        coverage: UsageCoverage {
            total_workspaces: summary.total_count,
            eligible_workspaces: summary.total_count,
            observed_disk_bytes: metrics.observed_disk_bytes,
            observed_disk_workspaces: metrics.observed_disk_workspaces,
            template_label_coverage: if metrics.template_labels_complete {
                TemplateLabelCoverage::Complete
            } else {
                TemplateLabelCoverage::Incomplete
            },
        },
    }))
}
