use super::*;
use crate::{quota::Resources, workspaces::AccessMode};

fn template() -> WorkspaceTemplateSpec {
    WorkspaceTemplateSpec::standard(
        "registry.example/workspace:1",
        AccessMode::Internal,
        Resources {
            cpu_millis: 1_000,
            memory_mib: 2_048,
            gpu_count: 0,
            disk_gib: 20,
        },
    )
}

#[test]
fn ready_immediate_setting_neither_switches_nor_cancels_a_pending_choice() {
    let mut spec = template();
    spec.buildkit = true;
    spec.buildkit_on_start = Some(false);
    let original = spec.clone();
    apply_buildkit(&mut spec, WorkspaceState::Ready, Some(true), None).unwrap();
    assert!(matches!(
        apply_buildkit(&mut spec, WorkspaceState::Ready, Some(false), None),
        Err(StorageError::WorkspaceSettingsUpdateConflict)
    ));
    assert_eq!(spec, original);
}

#[test]
fn conflicting_choices_do_not_change_the_snapshot() {
    for state in [WorkspaceState::Ready, WorkspaceState::Stopped] {
        let mut spec = template();
        let original = spec.clone();
        assert!(matches!(
            apply_buildkit(&mut spec, state, Some(false), Some(true)),
            Err(StorageError::WorkspaceSettingsUpdateConflict)
        ));
        assert_eq!(spec, original);
    }
}

#[test]
fn ready_cannot_schedule_a_buildkit_configuration_forbidden_by_restricted_ssh() {
    let mut spec = template();
    spec.restricted_ssh = true;
    spec.validate().unwrap();
    assert!(matches!(
        apply_buildkit(&mut spec, WorkspaceState::Ready, None, Some(true)),
        Err(StorageError::InvalidWorkspace)
    ));
    assert_eq!(spec.buildkit_on_start, None);
    assert!(!spec.buildkit);
}

#[test]
fn stopped_applies_either_explicit_choice_and_clears_the_pending_one() {
    for (immediate, next, expected) in [
        (Some(false), None, false),
        (None, Some(true), true),
        (Some(true), Some(true), true),
    ] {
        let mut spec = template();
        spec.buildkit_on_start = Some(true);
        apply_buildkit(&mut spec, WorkspaceState::Stopped, immediate, next).unwrap();
        assert_eq!(spec.buildkit, expected);
        assert_eq!(spec.buildkit_on_start, None);
    }
}
