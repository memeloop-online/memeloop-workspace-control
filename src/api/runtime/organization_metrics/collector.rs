use reqwest::Url;
use uuid::Uuid;

use crate::observability::Observability;

use super::OrganizationMetrics;
use super::query::{ScalarSample, client, promql_label_value, query_scalar};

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
        // A StatefulSet reuses the Pod name after a move. Match the UID before
        // collapsing mounts and duplicate scrapes to one series per claim.
        format!(
            "max by(namespace,persistentvolumeclaim) (\
             kube_pod_spec_volumes_persistentvolumeclaims_info{{volume=\"{volume}\"}} \
             and on(namespace,pod,uid) kube_pod_labels{{{}}} \
             and on(namespace,pod,uid) (kube_pod_status_phase{{phase=~\"Pending|Running\"}} == 1))",
            self.matcher
        )
    }

    fn home_claims(&self) -> String {
        // Generated and adopted project PVCs can lack organization/template
        // labels. Keep scoped, labelled Home PVCs observable even without a Pod.
        format!(
            "({} or on(namespace,persistentvolumeclaim) \
             max by(namespace,persistentvolumeclaim) (kube_persistentvolumeclaim_labels{{{},label_workspace_memeloop_dev_storage_role=\"home\"}}))",
            self.mounted_claims("workspace-data"),
            self.matcher,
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
        let active_count = format!("count({active_pods})");
        let home_claims = scope.home_claims();
        let pvc_usage = "max by(namespace,persistentvolumeclaim) (kubelet_volume_stats_used_bytes)";
        let disk = format!(
            "sum({pvc_usage} * on(namespace,persistentvolumeclaim) group_left() {home_claims})"
        );
        let pvcs = format!(
            "count({pvc_usage} * on(namespace,persistentvolumeclaim) group_left() {home_claims})"
        );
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
        query_scalar(&client, base_url, &queries.cpu, observability),
        query_scalar(&client, base_url, &queries.memory, observability),
        query_scalar(&client, base_url, &queries.active_pods, observability),
        query_scalar(
            &client,
            base_url,
            &queries.expected_containers,
            observability
        ),
        query_scalar(&client, base_url, &queries.cpu_containers, observability),
        query_scalar(&client, base_url, &queries.memory_containers, observability),
        query_scalar(&client, base_url, &queries.disk, observability),
        query_scalar(&client, base_url, &queries.pvcs, observability),
        query_scalar(&client, base_url, &queries.temporary, observability),
        query_scalar(&client, base_url, &queries.temporary_pvcs, observability,),
        query_scalar(
            &client,
            base_url,
            &queries.expected_temporary_pvcs,
            observability,
        ),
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
    let pvc_count_complete = pvcs
        .as_ref()
        .and_then(sample_count)
        .is_some_and(|count| count == expected_pvcs);
    let temporary_pvc_count_complete = active_complete
        && match (
            expected_temporary_pvcs.as_ref().and_then(sample_count),
            temporary_pvcs.as_ref().and_then(sample_count),
        ) {
            (Some(expected), Some(count)) => count == expected,
            _ => false,
        };
    let template_labels_complete = if restricted {
        active_complete && pvc_count_complete
    } else {
        true
    };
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
        disk_bytes: pvc_count_complete
            .then(|| disk.as_ref().and_then(sample_value))
            .flatten(),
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
        assert!(queries.cpu.contains("and on(namespace,pod,container)"));
        assert!(
            queries
                .disk
                .contains("label_workspace_memeloop_dev_storage_role=\"home\"")
        );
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
            let mounts = format!(
                "max by(namespace,persistentvolumeclaim) (kube_pod_spec_volumes_persistentvolumeclaims_info{{volume=\"{volume}\"}}"
            );
            assert!(query.contains(&mounts));
            assert!(query.contains(&pod_labels));
            assert!(query.contains("and on(namespace,pod,uid) (kube_pod_status_phase"));
        };
        let labelled_home = format!(
            "kube_persistentvolumeclaim_labels{{{},label_workspace_memeloop_dev_storage_role=\"home\"}}",
            scope.matcher
        );
        for query in [&queries.disk, &queries.pvcs] {
            assert_mount(query, "workspace-data");
            assert!(query.contains("or on(namespace,persistentvolumeclaim)"));
            assert!(query.contains(&labelled_home));
            assert!(!query.contains("workspace-scratch"));
        }
        for query in [
            &queries.temporary,
            &queries.temporary_pvcs,
            &queries.expected_temporary_pvcs,
        ] {
            assert_mount(query, "workspace-scratch");
            assert!(!query.contains("workspace-data"));
            assert!(!query.contains("kube_persistentvolumeclaim_labels"));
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
            false,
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
        assert_eq!(shared_only.temporary_bytes, None);
        assert!(shared_only.temporary_storage_complete);
    }
}
