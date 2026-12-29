//! Recognize scheduler causes without returning messages, host names or volume identities.
use std::{collections::BTreeSet, sync::Arc};

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::kubernetes::NodeGpu;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SchedulingBlocker {
    CpuCapacity,
    MemoryCapacity,
    GpuCapacity,
    StorageCapacity,
    NodeAffinity,
    VolumeAffinity,
    Taint,
    NodeUnavailable,
}

#[derive(Clone)]
pub struct SchedulingClassifier {
    gpu_resources: Arc<BTreeSet<String>>,
}

impl Default for SchedulingClassifier {
    fn default() -> Self {
        Self::new([])
    }
}

impl SchedulingClassifier {
    pub fn new<'a>(gpus: impl IntoIterator<Item = &'a NodeGpu>) -> Self {
        let mut names = BTreeSet::from([NodeGpu::DEFAULT_RESOURCE_NAME.to_owned()]);
        names.extend(gpus.into_iter().map(|gpu| gpu.resource_name.clone()));
        Self {
            gpu_resources: Arc::new(names),
        }
    }

    pub(crate) fn blockers(&self, message: Option<&str>) -> Vec<SchedulingBlocker> {
        let message = message.unwrap_or_default();
        let (mut cpu, mut memory, mut gpu, mut storage) = (false, false, false, false);
        // Compare whole resource tokens: memory.example/render is not memory.
        let words = message.split_ascii_whitespace();
        for (reason, resource) in words.clone().zip(words.skip(1)) {
            if !reason.eq_ignore_ascii_case("insufficient") {
                continue;
            }
            let name = resource.trim_end_matches([',', '.']);
            cpu |= name.eq_ignore_ascii_case("cpu");
            memory |= name.eq_ignore_ascii_case("memory");
            storage |= name.eq_ignore_ascii_case("storage");
            gpu |= self.gpu_resources.contains(name);
        }
        let message = message.to_ascii_lowercase();
        let matches = |phrases: &[&str]| phrases.iter().any(|phrase| message.contains(phrase));
        [
            (SchedulingBlocker::CpuCapacity, cpu),
            (SchedulingBlocker::MemoryCapacity, memory),
            (SchedulingBlocker::GpuCapacity, gpu),
            (
                SchedulingBlocker::StorageCapacity,
                storage
                    || matches(&[
                        "did not have enough free storage",
                        "not enough free storage",
                    ]),
            ),
            (
                SchedulingBlocker::NodeAffinity,
                matches(&[
                    "didn't match pod's node affinity",
                    "didn't match node selector",
                ]),
            ),
            (
                SchedulingBlocker::VolumeAffinity,
                matches(&[
                    "volume node affinity conflict",
                    "didn't match persistent volume's node affinity",
                ]),
            ),
            (
                SchedulingBlocker::Taint,
                matches(&["untolerated taint", "had taint"]),
            ),
            (
                SchedulingBlocker::NodeUnavailable,
                matches(&[
                    "node(s) were unschedulable",
                    "node(s) were not ready",
                    "node(s) not ready",
                ]),
            ),
        ]
        .into_iter()
        .filter_map(|(blocker, present)| present.then_some(blocker))
        .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scheduling_blockers(message: Option<&str>) -> Vec<SchedulingBlocker> {
        SchedulingClassifier::default().blockers(message)
    }

    #[test]
    fn extended_resources_do_not_match_builtin_prefixes() {
        let gpu = NodeGpu {
            resource_name: "memory.example/render".into(),
            runtime_class_name: None,
        };
        let classifier = SchedulingClassifier::new([&gpu, &gpu]);
        assert_eq!(classifier.gpu_resources.len(), 2);
        assert_eq!(
            classifier.blockers(Some("1 Insufficient memory.example/render")),
            vec![SchedulingBlocker::GpuCapacity]
        );
        assert!(
            classifier
                .blockers(Some(
                    "1 Insufficient cpu.example/render, 1 Insufficient storage.example/disk, 1 Insufficient memory-extra",
                ))
                .is_empty()
        );
        assert_eq!(
            classifier.blockers(Some(
                "1 Insufficient cpu, 1 Insufficient memory, 1 Insufficient storage.",
            )),
            vec![
                SchedulingBlocker::CpuCapacity,
                SchedulingBlocker::MemoryCapacity,
                SchedulingBlocker::StorageCapacity,
            ]
        );
    }

    #[test]
    fn repeated_gpu_shortages_preserve_other_capacity_and_placement_blockers() {
        let blockers = scheduling_blockers(Some(
            "2 Insufficient nvidia.com/gpu, 1 Insufficient memory, 1 Insufficient nvidia.com/gpu, 5 node(s) didn't match Pod's node affinity/selector",
        ));
        assert_eq!(
            blockers,
            vec![
                SchedulingBlocker::MemoryCapacity,
                SchedulingBlocker::GpuCapacity,
                SchedulingBlocker::NodeAffinity,
            ]
        );
    }

    #[test]
    fn scheduler_causes_are_specific_deduplicated_and_do_not_expose_identifiers() {
        let blockers = scheduling_blockers(Some(
            "0/8 nodes are available: 1 Insufficient cpu, 2 Insufficient cpu, 1 Insufficient memory, 3 node(s) didn't match Pod's node affinity/selector, 1 node(s) had volume node affinity conflict. private-host private-pvc",
        ));
        assert_eq!(
            blockers,
            vec![
                SchedulingBlocker::CpuCapacity,
                SchedulingBlocker::MemoryCapacity,
                SchedulingBlocker::NodeAffinity,
                SchedulingBlocker::VolumeAffinity
            ]
        );
        let json = serde_json::to_string(&blockers).unwrap();
        assert_eq!(
            json,
            r#"["cpu_capacity","memory_capacity","node_affinity","volume_affinity"]"#
        );
        assert!(!json.contains("private"));
    }

    #[test]
    fn csi_storage_capacity_is_separate_from_volume_topology() {
        assert_eq!(
            scheduling_blockers(Some(
                "0/8 nodes are available: 1 node(s) did not have enough free storage, 7 node(s) didn't match Pod's node affinity/selector."
            )),
            vec![
                SchedulingBlocker::StorageCapacity,
                SchedulingBlocker::NodeAffinity
            ]
        );
        assert_eq!(
            scheduling_blockers(Some("1 node(s) had volume node affinity conflict")),
            vec![SchedulingBlocker::VolumeAffinity]
        );
    }

    #[test]
    fn scheduler_constraints_override_generic_volume_and_memory_categories() {
        use crate::storage::RuntimeEventCategory;

        for message in [
            "1 Insufficient cpu",
            "1 Insufficient memory",
            "1 node(s) did not have enough free storage for volume private-pvc",
            "1 node(s) had volume node affinity conflict",
        ] {
            assert_eq!(
                super::super::runtime_event_category(Some("FailedScheduling"), Some(message)),
                RuntimeEventCategory::Scheduling,
            );
        }
        assert_eq!(
            super::super::runtime_event_category(
                Some("FailedScheduling"),
                Some(
                    "waiting for ephemeral volume controller to create persistentvolumeclaim private-pvc"
                ),
            ),
            RuntimeEventCategory::TemporaryStorageProvisioning,
        );
    }

    #[test]
    fn known_node_constraints_and_unknown_scheduler_messages_are_safe() {
        assert_eq!(
            scheduling_blockers(Some(
                "1 node(s) had untolerated taint {private.example/key: value}, 1 node(s) were unschedulable"
            )),
            vec![SchedulingBlocker::Taint, SchedulingBlocker::NodeUnavailable]
        );
        for message in [
            None,
            Some(""),
            Some("sensitive unknown scheduler diagnostic"),
            Some(
                "waiting for ephemeral volume controller to create persistentvolumeclaim private-pvc",
            ),
        ] {
            assert!(scheduling_blockers(message).is_empty());
        }
    }
}
