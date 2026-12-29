use super::{ResolvedPlacement, ResourceBuilder, Workspace, WorkspaceState, builder, workspace};
use k8s_openapi::api::core::v1::PodSpec;

const DEVICE: &str = "devices.example.org/graphics";
const DEFAULT: &str = "nvidia.com/gpu";

fn gpu_builder() -> ResourceBuilder {
    let mut builder = builder();
    builder.gpu_by_node = serde_json::from_value(serde_json::json!({
        "worker-a": {"resourceName": DEVICE, "runtimeClassName": "graphics"},
        "worker-b": {"resourceName": DEVICE},
        "worker-c": {"resourceName": DEVICE, "runtimeClassName": "graphics"},
        "worker-d": {"resourceName": "devices.example.org/compute", "runtimeClassName": "graphics"}
    }))
    .unwrap();
    builder
}

fn render(node: Option<&str>, count: u32, runtime: Option<&str>) -> PodSpec {
    let mut workspace = workspace(WorkspaceState::Ready);
    workspace.node_name = node.map(str::to_owned);
    workspace.template.resources.gpu_count = count;
    workspace.template.runtime_class_name = runtime.map(str::to_owned);
    render_placement(&workspace, &ResolvedPlacement::default())
}

fn render_placement(workspace: &Workspace, placement: &ResolvedPlacement) -> PodSpec {
    let desired = gpu_builder()
        .build_with_placement(workspace, placement)
        .unwrap();
    desired.stateful_set.spec.unwrap().template.spec.unwrap()
}

fn assert_devices(pod: &PodSpec, expected: Option<&str>) {
    let main = pod
        .containers
        .iter()
        .find(|c| c.name == "workspace")
        .unwrap();
    let resources = main.resources.as_ref().unwrap();
    for map in [&resources.requests, &resources.limits] {
        let map = map.as_ref().unwrap();
        for name in [DEVICE, DEFAULT] {
            assert_eq!(
                map.get(name).map(|q| q.0.as_str()),
                (expected == Some(name)).then_some("2"),
                "{name}"
            );
        }
    }
}

#[test]
fn explicit_gpu_node_sets_device_and_optional_runtime() {
    let pod = render(Some("worker-a"), 2, None);
    assert_devices(&pod, Some(DEVICE));
    assert_eq!(pod.runtime_class_name.as_deref(), Some("graphics"));

    let pod = render(Some("worker-b"), 2, None);
    assert_devices(&pod, Some(DEVICE));
    assert_eq!(pod.runtime_class_name, None);
}

#[test]
fn template_isolation_wins_over_gpu_runtime() {
    let pod = render(Some("worker-a"), 2, Some("sandbox"));
    assert_devices(&pod, Some(DEVICE));
    assert_eq!(pod.runtime_class_name.as_deref(), Some("sandbox"));
}

#[test]
fn restricted_ssh_keeps_standard_runtime_and_mapped_gpu() {
    let mut workspace = workspace(WorkspaceState::Ready);
    workspace.node_name = Some("worker-a".into());
    workspace.template.resources.gpu_count = 2;
    workspace.template.restricted_ssh = true;

    let desired = gpu_builder().build(&workspace).unwrap();
    let pod = desired.stateful_set.spec.unwrap().template.spec.unwrap();
    assert_eq!(pod.runtime_class_name, None);
    assert_devices(&pod, Some(DEVICE));
}

#[test]
fn unconstrained_and_unmapped_placement_keep_standard_gpu() {
    for node in [None, Some("other")] {
        let pod = render(node, 2, None);
        assert_devices(&pod, Some(DEFAULT));
        assert_eq!(pod.runtime_class_name, None);
    }
}

#[test]
fn explicit_node_then_hostname_selector_take_precedence_over_pool() {
    let mut ws = workspace(WorkspaceState::Ready);
    ws.template.resources.gpu_count = 2;
    let mut placement = ResolvedPlacement {
        required_hosts: vec!["worker-a".into(), "worker-b".into()],
        ..Default::default()
    };
    placement
        .selector
        .insert("kubernetes.io/hostname".into(), "worker-a".into());
    let pod = render_placement(&ws, &placement);
    assert_devices(&pod, Some(DEVICE));
    assert_eq!(pod.runtime_class_name.as_deref(), Some("graphics"));
    assert_eq!(pod.node_selector.as_ref(), Some(&placement.selector));

    ws.node_name = Some("worker-b".into());
    let pod = render_placement(&ws, &placement);
    assert_devices(&pod, Some(DEVICE));
    assert_eq!(pod.runtime_class_name, None);

    ws.node_name = Some("unknown".into());
    assert_devices(&render_placement(&ws, &placement), Some(DEFAULT));
}

#[test]
fn automatic_gpu_requires_identical_mappings_on_all_eligible_hosts() {
    let mut ws = workspace(WorkspaceState::Ready);
    ws.template.resources.gpu_count = 2;
    ws.template.automatic_excluded_hosts = vec!["manual".into()];
    let mut placement = ResolvedPlacement {
        preferred_hosts: vec!["worker-a".into()],
        ..Default::default()
    };
    for (hosts, mapped) in [
        (vec![], false),
        (vec!["manual"], false),
        (vec!["worker-a"], true),
        (vec!["worker-a", "worker-c", "manual"], true),
        (vec!["worker-a", "worker-b"], false),
        (vec!["worker-a", "worker-d"], false),
        (vec!["worker-a", "unknown"], false),
    ] {
        placement.required_hosts = hosts.into_iter().map(String::from).collect();
        let pod = render_placement(&ws, &placement);
        assert_devices(&pod, Some(if mapped { DEVICE } else { DEFAULT }));
        assert_eq!(
            pod.runtime_class_name.as_deref(),
            mapped.then_some("graphics")
        );
    }
}

#[test]
fn pool_gpu_respects_template_runtime_and_zero_count() {
    let mut ws = workspace(WorkspaceState::Ready);
    let placement = ResolvedPlacement {
        required_hosts: vec!["worker-a".into()],
        ..Default::default()
    };
    let pod = render_placement(&ws, &placement);
    assert_devices(&pod, None);
    assert_eq!(pod.runtime_class_name, None);

    ws.template.resources.gpu_count = 2;
    ws.template.runtime_class_name = Some("sandbox".into());
    let pod = render_placement(&ws, &placement);
    assert_devices(&pod, Some(DEVICE));
    assert_eq!(pod.runtime_class_name.as_deref(), Some("sandbox"));
}

#[test]
fn cpu_only_workspace_ignores_node_gpu_settings() {
    for runtime in [None, Some("sandbox")] {
        let pod = render(Some("worker-a"), 0, runtime);
        assert_devices(&pod, None);
        assert_eq!(pod.runtime_class_name.as_deref(), runtime);
    }
}
