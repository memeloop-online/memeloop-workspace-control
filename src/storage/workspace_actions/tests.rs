use super::*;
use crate::{quota::Resources, workspaces::AccessMode};

#[test]
fn recovery_and_restart_do_not_consume_a_pending_choice() {
    let mut template = WorkspaceTemplateSpec::standard(
        "registry.example/workspace:1",
        AccessMode::Internal,
        Resources {
            cpu_millis: 1_000,
            memory_mib: 2_048,
            gpu_count: 0,
            disk_gib: 20,
        },
    );
    template.buildkit_on_start = Some(true);
    let yaml = WorkspaceTemplateDocument::new("Template", template.clone())
        .to_yaml()
        .unwrap();
    let original = template.clone();
    for (state, transition) in [
        (
            WorkspaceState::Ready,
            StoredTransition::Observation(WorkspaceObservation::NotReady),
        ),
        (
            WorkspaceState::Ready,
            StoredTransition::Action(WorkspaceAction::Restart),
        ),
        (
            WorkspaceState::Failed,
            StoredTransition::Action(WorkspaceAction::Start),
        ),
        (
            WorkspaceState::Stopped,
            StoredTransition::Action(WorkspaceAction::Delete),
        ),
    ] {
        let start_yaml = transition.is_start().then_some(yaml.as_str());
        let updated = buildkit_start_snapshot(state, &mut template, start_yaml).unwrap();
        assert_eq!(updated, None);
        assert_eq!(template, original);
    }
}
