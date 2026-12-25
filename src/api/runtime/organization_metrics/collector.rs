use reqwest::Url;
use uuid::Uuid;

use crate::api::runtime::unix_timestamp;
use crate::observability::Observability;
use crate::workspace_runtime::WORKSPACE_NAMESPACE;

use super::OrganizationMetrics;
use super::query::{ScalarSample, client, promql_label_value, query_scalar_at};

#[derive(Debug, Clone)]
struct MetricScope {
    matcher: String,
    restricted: bool,
    impossible: bool,
}

impl MetricScope {
    fn new(installation_id: &str, organization_id: Uuid, template_ids: Option<&[Uuid]>) -> Self {
        let mut labels = vec![
            format!(
                "label_workspace_memeloop_dev_owner_installation=\"{}\"",
                promql_label_value(installation_id),
            ),
            format!("label_workspace_memeloop_dev_organization_id=\"{organization_id}\""),
        ];
        let (restricted, impossible) = match template_ids {
            None => (false, false),
            Some([]) => (true, true),
            Some(template_ids) => {
                labels.push(format!(
                    "label_workspace_memeloop_dev_template_id=~\"{}\"",
                    template_ids
                        .iter()
                        .map(Uuid::to_string)
                        .collect::<Vec<_>>()
                        .join("|"),
                ));
                (true, false)
            }
        };
        Self {
            matcher: labels.join(","),
            restricted,
            impossible,
        }
    }

    fn labels(&self) -> String {
        format!(
            "max by(namespace,pod) (kube_pod_labels{{{}}})",
            self.matcher
        )
    }

    fn active_pods(&self) -> String {
        format!(
            "max by(namespace,pod) ((kube_pod_status_phase{{phase=~\"Pending|Running\"}} == 1) * on(namespace,pod) group_left() {})",
            self.labels()
        )
    }

    fn mounted_claims(&self, volume: &str) -> String {
        // Only the workspace's ordinal-zero Pod identifies its current claim.
        // Retained PVCs can still have Home labels and be mounted by migration
        // jobs. Match the Pod UID before deduplicating across scrapes.
        format!(
            "max by(namespace,persistentvolumeclaim) (\
             kube_pod_spec_volumes_persistentvolumeclaims_info{{namespace=\"{WORKSPACE_NAMESPACE}\",pod=~\"w-[0-9a-f]{{16}}-0\",volume=\"{volume}\"}} \
             and on(namespace,pod,uid) kube_pod_labels{{{}}} \
             and on(namespace,pod,uid) (kube_pod_status_phase{{phase=~\"Pending|Running\"}} == 1))",
            self.matcher
        )
    }
}

struct QueryExpressions {
    cpu: String,
    memory: String,
    active_pods: String,
    expected_containers: String,
    cpu_containers: String,
    memory_containers: String,
    disk: String,
    pvcs: String,
    temporary: String,
    temporary_pvcs: String,
    expected_temporary_pvcs: String,
}

impl QueryExpressions {
    fn for_scope(scope: &MetricScope) -> Self {
        let active_pods = scope.active_pods();
        let container_info = "max by(namespace,pod,container) (kube_pod_container_info{container!=\"\",container!=\"POD\"})";
        let cpu_metric = format!(
            "(max by(namespace,pod,container) (rate(container_cpu_usage_seconds_total{{container!=\"\",container!=\"POD\"}}[5m])) and on(namespace,pod,container) {container_info})"
        );
        let memory_metric = format!(
            "(max by(namespace,pod,container) (container_memory_working_set_bytes{{container!=\"\",container!=\"POD\"}}) and on(namespace,pod,container) {container_info})"
        );
        let cpu_containers =
            format!("count({cpu_metric} * on(namespace,pod) group_left() {active_pods})");
        let memory_containers =
            format!("count({memory_metric} * on(namespace,pod) group_left() {active_pods})");
        let expected_containers =
            format!("count({container_info} * on(namespace,pod) group_left() {active_pods})");
        let cpu =
            format!("1000 * sum({cpu_metric} * on(namespace,pod) group_left() {active_pods})");
        let memory = format!(
            "sum({memory_metric} * on(namespace,pod) group_left() {active_pods}) / 1048576"
        );
        let active_count = format!("count({active_pods}) or vector(0)");
        let home_claims = scope.mounted_claims("workspace-data");
        let pvc_usage = "max by(namespace,persistentvolumeclaim) (kubelet_volume_stats_used_bytes)";
        let home_usage =
            format!("{pvc_usage} * on(namespace,persistentvolumeclaim) group_left() {home_claims}");
        let disk = format!("sum({home_usage})");
        let pvcs = format!("count({home_usage}) or vector(0)");
        let temporary_claims = scope.mounted_claims("workspace-scratch");
        let temporary = format!(
            "sum({pvc_usage} * on(namespace,persistentvolumeclaim) group_left() {temporary_claims})"
        );
        let temporary_pvcs = format!(
            "count({pvc_usage} * on(namespace,persistentvolumeclaim) group_left() {temporary_claims}) or vector(0)"
        );
        let expected_temporary_pvcs = format!("count({temporary_claims}) or vector(0)");
        Self {
            cpu,
            memory,
            active_pods: active_count,
            expected_containers,
            cpu_containers,
            memory_containers,
            disk,
            pvcs,
            temporary,
            temporary_pvcs,
            expected_temporary_pvcs,
        }
    }
}

pub(super) async fn collect(
    base_url: Option<&Url>,
    installation_id: &str,
    organization_id: Uuid,
    template_ids: Option<&[Uuid]>,
    expected_active: u64,
    expected_pvcs: u64,
    observability: &Observability,
) -> OrganizationMetrics {
    let scope = MetricScope::new(installation_id, organization_id, template_ids);
    if scope.impossible {
        return OrganizationMetrics::default();
    }
    let Some(base_url) = base_url else {
        return unavailable(scope.restricted);
    };
    let Ok(client) = client() else {
        return unavailable(scope.restricted);
    };
    let queries = QueryExpressions::for_scope(&scope);
    // Evaluate sums and coverage counts at one instant, even across a scrape.
    let evaluated_at = unix_timestamp();
    let query =
        |expression| query_scalar_at(&client, base_url, expression, observability, evaluated_at);
    let (
        cpu,
        memory,
        active_pods,
        expected_containers,
        cpu_containers,
        memory_containers,
        disk,
        pvcs,
        temporary,
        temporary_pvcs,
        expected_temporary_pvcs,
    ) = tokio::join!(
        query(&queries.cpu),
        query(&queries.memory),
        query(&queries.active_pods),
        query(&queries.expected_containers),
        query(&queries.cpu_containers),
        query(&queries.memory_containers),
        query(&queries.disk),
        query(&queries.pvcs),
        query(&queries.temporary),
        query(&queries.temporary_pvcs),
        query(&queries.expected_temporary_pvcs),
    );

    assemble_metrics(
        scope.restricted,
        cpu,
        memory,
        active_pods,
        expected_containers,
        cpu_containers,
        memory_containers,
        disk,
        pvcs,
        temporary,
        temporary_pvcs,
        expected_temporary_pvcs,
        expected_active,
        expected_pvcs,
    )
}

fn unavailable(restricted: bool) -> OrganizationMetrics {
    OrganizationMetrics {
        template_labels_complete: !restricted,
        ..OrganizationMetrics::default()
    }
}

fn sample_count(sample: &ScalarSample) -> Option<u64> {
    if !sample.value.is_finite()
        || sample.value < 0.0
        || sample.value.fract() != 0.0
        || sample.value > u64::MAX as f64
    {
        return None;
    }
    Some(sample.value as u64)
}

fn sample_value(sample: &ScalarSample) -> Option<u64> {
    if !sample.value.is_finite() || sample.value < 0.0 {
        return None;
    }
    let rounded = sample.value.round();
    if rounded > u64::MAX as f64 {
        return None;
    }
    Some(rounded as u64)
}

#[allow(clippy::too_many_arguments)]
fn assemble_metrics(
    restricted: bool,
    cpu: Option<ScalarSample>,
    memory: Option<ScalarSample>,
    active_pods: Option<ScalarSample>,
    expected_containers: Option<ScalarSample>,
    cpu_containers: Option<ScalarSample>,
    memory_containers: Option<ScalarSample>,
    disk: Option<ScalarSample>,
    pvcs: Option<ScalarSample>,
    temporary: Option<ScalarSample>,
    temporary_pvcs: Option<ScalarSample>,
    expected_temporary_pvcs: Option<ScalarSample>,
    expected_active: u64,
    expected_pvcs: u64,
) -> OrganizationMetrics {
    let active_complete = active_pods
        .as_ref()
        .and_then(sample_count)
        .is_some_and(|count| count == expected_active);
    let containers_complete = match (
        expected_containers.as_ref().and_then(sample_count),
        cpu_containers.as_ref().and_then(sample_count),
        memory_containers.as_ref().and_then(sample_count),
    ) {
        (Some(expected), Some(cpu), Some(memory)) => expected == cpu && expected == memory,
        _ => false,
    };
    // Each active workspace mounts one Home. A stale or excess claim must
    // never fill the gap left by a stopped workspace.
    let observed_disk_workspaces = pvcs
        .as_ref()
        .and_then(sample_count)
        .filter(|&count| count <= expected_active && count <= expected_pvcs);
    let observed_disk_bytes = observed_disk_workspaces
        .filter(|&count| count > 0)
        .and_then(|_| disk.as_ref().and_then(sample_value));
    let pvc_count_complete = observed_disk_workspaces == Some(expected_pvcs);
    let temporary_pvc_count_complete = active_complete
        && match (
            expected_temporary_pvcs.as_ref().and_then(sample_count),
            temporary_pvcs.as_ref().and_then(sample_count),
        ) {
            (Some(expected), Some(count)) => count == expected,
            _ => false,
        };
    // Template scope is established by active Pod labels, not by the presence
    // of kubelet samples for every Home (including stopped workspaces).
    let template_labels_complete = !restricted || active_complete;
    let metrics_complete = active_complete && containers_complete;
    let observed_at = [
        cpu.as_ref(),
        memory.as_ref(),
        disk.as_ref(),
        temporary.as_ref(),
    ]
    .into_iter()
    .flatten()
    .map(|sample| sample.observed_at)
    .min();
    OrganizationMetrics {
        cpu_millis: metrics_complete
            .then(|| cpu.as_ref().and_then(sample_value))
            .flatten(),
        memory_mib: metrics_complete
            .then(|| memory.as_ref().and_then(sample_value))
            .flatten(),
        disk_bytes: observed_disk_bytes.filter(|_| pvc_count_complete),
        observed_disk_bytes,
        observed_disk_workspaces,
        temporary_bytes: temporary_pvc_count_complete
            .then(|| temporary.as_ref().and_then(sample_value))
            .flatten(),
        observed_at,
        template_labels_complete,
        temporary_storage_complete: temporary_pvc_count_complete,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_scope_is_uuid_only_and_empty_scope_is_not_unrestricted() {
        let organization_id = Uuid::nil();
        let first = Uuid::from_u128(1);
        let second = Uuid::from_u128(2);
        let scope = MetricScope::new("install", organization_id, Some(&[first, second]));
        assert!(scope.restricted);
        assert!(!scope.impossible);
        assert!(scope.matcher.contains(&first.to_string()));
        assert!(scope.matcher.contains(&second.to_string()));
        let empty = MetricScope::new("install", organization_id, Some(&[]));
        assert!(empty.restricted);
        assert!(empty.impossible);
        assert!(!empty.matcher.contains("template_id=~"));
    }

    #[test]
    fn expressions_deduplicate_scrapes_before_summing() {
        let scope = MetricScope::new("install", Uuid::nil(), None);
        let queries = QueryExpressions::for_scope(&scope);
        assert!(queries.cpu.contains("max by(namespace,pod,container)"));
        assert!(queries.memory.contains("max by(namespace,pod,container)"));
        assert!(
            queries
                .disk
                .contains("max by(namespace,persistentvolumeclaim)")
        );
        assert!(queries.cpu.contains("container!=\"\""));
        assert!(queries.cpu.contains("container!=\"POD\""));
        assert!(queries.active_pods.contains("== 1"));
        assert!(queries.active_pods.ends_with("or vector(0)"));
        assert!(queries.cpu.contains("and on(namespace,pod,container)"));
        assert!(queries.pvcs.ends_with("or vector(0)"));
        assert!(!queries.disk.contains("or vector(0)"));
        assert!(queries.expected_temporary_pvcs.contains("or vector(0)"));
        assert!(queries.temporary_pvcs.contains("or vector(0)"));
    }

    #[test]
    fn mounted_project_and_generated_home_claims_use_the_scoped_pod_identity() {
        let scope = MetricScope::new("install", Uuid::from_u128(1), Some(&[Uuid::from_u128(2)]));
        let queries = QueryExpressions::for_scope(&scope);
        let pod_labels = format!(
            "and on(namespace,pod,uid) kube_pod_labels{{{}}}",
            scope.matcher
        );
        let assert_mount = |query: &str, volume: &str| {
            assert!(query.contains("max by(namespace,persistentvolumeclaim) (kube_pod_spec_volumes_persistentvolumeclaims_info"));
            assert!(query.contains(&format!("namespace=\"{WORKSPACE_NAMESPACE}\"")));
            assert!(query.contains(r#"pod=~"w-[0-9a-f]{16}-0""#));
            assert!(query.contains(&format!("volume=\"{volume}\"")));
            assert!(query.contains(&pod_labels));
            assert!(query.contains("and on(namespace,pod,uid) (kube_pod_status_phase"));
            assert!(!query.contains("kube_persistentvolumeclaim_labels"));
        };
        for query in [&queries.disk, &queries.pvcs] {
            assert_mount(query, "workspace-data");
            assert!(!query.contains("or on(namespace,persistentvolumeclaim)"));
            assert!(!query.contains("workspace-scratch"));
        }
        for query in [
            &queries.temporary,
            &queries.temporary_pvcs,
            &queries.expected_temporary_pvcs,
        ] {
            assert_mount(query, "workspace-scratch");
            assert!(!query.contains("workspace-data"));
            assert!(!query.contains("label_workspace_memeloop_dev_workspace_id"));
        }
    }

    fn sample(value: f64) -> Option<ScalarSample> {
        Some(ScalarSample {
            value,
            observed_at: 100,
        })
    }

    #[test]
    fn stopped_workspace_keeps_home_total_unknown_without_losing_observations() {
        let with_homes = |active, usage, count| {
            assemble_metrics(
                true,
                None,
                None,
                sample(active as f64),
                None,
                None,
                None,
                usage,
                count,
                None,
                None,
                None,
                active,
                17,
            )
        };
        let partial = with_homes(16, sample(123.0), sample(16.0));
        assert!(partial.template_labels_complete);
        assert_eq!(partial.disk_bytes, None);
        assert_eq!(partial.observed_disk_bytes, Some(123));
        assert_eq!(partial.observed_disk_workspaces, Some(16));
        assert_eq!(partial.observed_at, Some(100));

        // A missing sample on a live workspace also reduces coverage. A
        // measured zero is different from having no measurement.
        let empty = with_homes(16, sample(0.0), sample(15.0));
        assert!(empty.template_labels_complete);
        assert_eq!(empty.disk_bytes, None);
        assert_eq!(empty.observed_disk_bytes, Some(0));
        assert_eq!(empty.observed_disk_workspaces, Some(15));
        let absent = with_homes(0, None, sample(0.0));
        assert!(absent.template_labels_complete);
        assert_eq!(absent.disk_bytes, None);
        assert_eq!(absent.observed_disk_bytes, None);
        assert_eq!(absent.observed_disk_workspaces, Some(0));

        // An extra claim cannot make the stopped workspace look observed.
        for count in [sample(17.0), None] {
            let invalid = with_homes(16, sample(123.0), count);
            assert!(invalid.template_labels_complete);
            assert_eq!(invalid.disk_bytes, None);
            assert_eq!(invalid.observed_disk_bytes, None);
            assert_eq!(invalid.observed_disk_workspaces, None);
        }
    }

    #[test]
    fn partial_or_mismatched_coverage_is_null_not_zero() {
        let metrics = assemble_metrics(
            true,
            sample(1000.0),
            sample(2.0),
            sample(1.0),
            sample(2.0),
            sample(1.0),
            sample(2.0),
            sample(123.0),
            sample(1.0),
            sample(456.0),
            sample(1.0),
            sample(2.0),
            2,
            1,
        );
        assert_eq!(metrics.cpu_millis, None);
        assert_eq!(metrics.memory_mib, None);
        assert_eq!(metrics.disk_bytes, Some(123));
        assert_eq!(metrics.temporary_bytes, None);
        assert!(!metrics.temporary_storage_complete);
        assert!(!metrics.template_labels_complete);
    }

    #[test]
    fn pvc_count_mismatch_nulls_disk_but_keeps_complete_pod_scope() {
        let metrics = assemble_metrics(
            true,
            sample(1000.0),
            sample(2.0),
            sample(1.0),
            sample(2.0),
            sample(2.0),
            sample(2.0),
            sample(123.0),
            sample(0.0),
            sample(456.0),
            sample(1.0),
            sample(1.0),
            1,
            1,
        );
        assert_eq!(metrics.cpu_millis, Some(1000));
        assert_eq!(metrics.memory_mib, Some(2));
        assert_eq!(metrics.disk_bytes, None);
        assert_eq!(metrics.observed_disk_bytes, None);
        assert_eq!(metrics.observed_disk_workspaces, Some(0));
        assert_eq!(metrics.temporary_bytes, Some(456));
        assert!(metrics.temporary_storage_complete);
        assert!(metrics.template_labels_complete);
    }

    #[test]
    fn missing_sidecar_metric_cannot_complete_cpu_or_memory() {
        let metrics = assemble_metrics(
            false,
            sample(1000.0),
            sample(2.0),
            sample(1.0),
            sample(2.0),
            sample(1.0),
            sample(2.0),
            sample(123.0),
            sample(1.0),
            sample(456.0),
            sample(1.0),
            sample(1.0),
            1,
            1,
        );
        assert_eq!(metrics.cpu_millis, None);
        assert_eq!(metrics.memory_mib, None);
    }

    #[test]
    fn temporary_storage_requires_complete_active_pod_scope() {
        let metrics = assemble_metrics(
            false,
            sample(1000.0),
            sample(2.0),
            sample(0.0),
            sample(2.0),
            sample(2.0),
            sample(2.0),
            sample(123.0),
            sample(1.0),
            sample(456.0),
            sample(1.0),
            sample(1.0),
            1,
            1,
        );
        assert_eq!(metrics.temporary_bytes, None);
        assert!(!metrics.temporary_storage_complete);
    }

    #[test]
    fn temporary_pvc_coverage_excludes_shared_workspaces() {
        let mixed = assemble_metrics(
            false,
            sample(1000.0),
            sample(2.0),
            sample(2.0),
            sample(2.0),
            sample(2.0),
            sample(2.0),
            sample(123.0),
            sample(2.0),
            sample(456.0),
            sample(1.0),
            sample(1.0),
            2,
            2,
        );
        assert_eq!(mixed.disk_bytes, Some(123));
        assert_eq!(mixed.temporary_bytes, Some(456));
        assert!(mixed.temporary_storage_complete);

        let shared_only = assemble_metrics(
            false,
            sample(1000.0),
            sample(2.0),
            sample(1.0),
            sample(1.0),
            sample(1.0),
            sample(1.0),
            sample(123.0),
            sample(1.0),
            None,
            sample(0.0),
            sample(0.0),
            1,
            1,
        );
        assert_eq!(shared_only.disk_bytes, Some(123));
        assert_eq!(shared_only.observed_disk_bytes, Some(123));
        assert_eq!(shared_only.observed_disk_workspaces, Some(1));
        assert_eq!(shared_only.temporary_bytes, None);
        assert!(shared_only.temporary_storage_complete);
    }
}
