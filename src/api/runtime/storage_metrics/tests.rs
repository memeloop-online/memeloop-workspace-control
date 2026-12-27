use super::*;

fn identity(name: &str, created_at: i64) -> StorageIdentity {
    StorageIdentity {
        key: (WORKSPACE_NAMESPACE.to_owned(), name.to_owned()),
        created_at: Some(created_at),
    }
}

fn sample_body() -> String {
    serde_json::json!({
        "status": "success",
        "data": {
            "resultType": "matrix",
            "result": [
                {
                    "metric": {
                        "__name__": METRICS[0], "namespace": WORKSPACE_NAMESPACE,
                        "persistentvolumeclaim": "pvc-a", "instance": "old"
                    },
                    "values": [[1_000.0, "50"], [1_005.0, "NaN"]]
                },
                {
                    "metric": {
                        "__name__": METRICS[0], "namespace": WORKSPACE_NAMESPACE,
                        "persistentvolumeclaim": "pvc-a", "instance": "new"
                    },
                    "values": [[1_015.0, "90"]]
                },
                {
                    "metric": {
                        "__name__": METRICS[1], "namespace": WORKSPACE_NAMESPACE,
                        "persistentvolumeclaim": "pvc-a"
                    },
                    "values": [[1_010.0, "100"]]
                },
                {
                    "metric": {
                        "__name__": METRICS[2], "namespace": WORKSPACE_NAMESPACE,
                        "persistentvolumeclaim": "pvc-a"
                    },
                    "values": [[1_012.0, "10"]]
                },
                {
                    "metric": {
                        "__name__": METRICS[0], "namespace": "outside-workspace-namespace",
                        "persistentvolumeclaim": "pvc-a"
                    },
                    "values": [[1_020.0, "100000"]]
                }
            ]
        }
    })
    .to_string()
}

#[test]
fn snapshots_report_actual_sample_time_and_drop_precreation_values() {
    let snapshot = StorageMetricBatch {
        enabled: true,
        volumes: parse_response(sample_body().as_bytes()).unwrap(),
    };
    assert_eq!(snapshot.volumes.len(), 1);
    let current = identity("pvc-a", 990);
    let reading = |identity: &StorageIdentity, now| {
        snapshot.telemetry(Some(identity), 200, StorageBacking::PersistentVolume, now)
    };
    let exact = reading(&current, 1_100);
    assert!(matches!(exact.coverage, StorageTelemetryCoverage::Exact));
    assert_eq!(exact.observed_at, Some(1_010));
    assert_eq!(exact.used_bytes, Some(90));
    assert_eq!(exact.available_inodes, None);
    assert!(matches!(exact.pressure, Some(StoragePressure::Critical)));
    let stale = reading(&current, 2_000);
    assert!(matches!(stale.coverage, StorageTelemetryCoverage::Stale));
    assert_eq!(stale.used_bytes, Some(90));
    for claim in [identity("pvc-unknown", 980), identity("pvc-a", 1_010)] {
        let unavailable = reading(&claim, 1_100);
        assert!(matches!(
            unavailable.coverage,
            StorageTelemetryCoverage::Unavailable
        ));
        assert_eq!(unavailable.configured_bytes, 200);
        assert_eq!(unavailable.used_bytes, None);
    }
}

const TOTAL: &str = "kubelet_volume_stats_inodes";
const FREE: &str = "kubelet_volume_stats_inodes_free";

fn inode_reading(samples: &[(&str, &str, f64, &str)]) -> Option<u64> {
    let claim = identity("pvc-a", 1_001);
    let mut response: serde_json::Value = serde_json::from_str(&sample_body()).unwrap();
    let rows = response["data"]["result"].as_array_mut().unwrap();
    for &(metric, instance, timestamp, value) in samples {
        rows.push(serde_json::json!({
            "metric": {"__name__": metric, "namespace": WORKSPACE_NAMESPACE,
                       "persistentvolumeclaim": "pvc-a", "instance": instance},
            "values": [[timestamp, value]]
        }));
    }
    let batch = StorageMetricBatch {
        enabled: true,
        volumes: parse_response(response.to_string().as_bytes()).unwrap(),
    };
    let sample = batch.telemetry(Some(&claim), 200, StorageBacking::PersistentVolume, 1_300);
    assert!(matches!(sample.coverage, StorageTelemetryCoverage::Exact));
    assert_eq!(sample.available_bytes, Some(10));
    sample.available_inodes
}

#[test]
fn inode_samples_must_be_supported_fresh_and_from_this_claim() {
    let reading =
        |total, free, at| inode_reading(&[(TOTAL, "node", at, total), (FREE, "node", at, free)]);
    assert_eq!(reading("512", "0", 1_010.5), Some(0));
    assert_eq!(reading("512", "1.0", 1_300.0), Some(1));
    assert_eq!(reading("0", "0", 1_010.0), None);
    assert_eq!(reading("512", "513", 1_010.0), None);
    assert_eq!(reading("512", "0.4", 1_010.0), None);
    assert_eq!(reading("512", "0", 995.0), None);
    assert_eq!(reading("512", "0", 1_001.0), None);
    assert_eq!(reading("512", "0", 1_300.1), None);
}

#[test]
fn inode_observation_never_combines_sources_or_scrapes() {
    let total = (TOTAL, "a", 1_010.1, "512");
    let free = (FREE, "a", 1_010.1, "10");
    let zero = (FREE, "a", 1_010.2, "0");
    assert_eq!(inode_reading(&[total, zero]), None);
    assert_eq!(inode_reading(&[zero, free, total]), None);
    assert_eq!(inode_reading(&[total, (FREE, "b", 1_010.1, "0")]), None);
    assert_eq!(
        inode_reading(&[total, free, (FREE, "a", 1_010.1, "0")]),
        None
    );
    let invalid = (TOTAL, "a", 1_010.2, "NaN");
    assert_eq!(inode_reading(&[total, free, invalid, zero]), None);
    let new_total = (TOTAL, "a", 1_010.2, "512");
    assert_eq!(inode_reading(&[zero, total, new_total, free]), Some(0));
    assert_eq!(inode_reading(&[free, total, new_total, zero]), Some(0));
}

#[test]
fn storage_pressure_uses_warning_and_critical_thresholds() {
    assert!(matches!(storage_pressure(79.9), StoragePressure::Normal));
    assert!(matches!(storage_pressure(80.0), StoragePressure::Warning));
    assert!(matches!(storage_pressure(90.0), StoragePressure::Critical));
}
