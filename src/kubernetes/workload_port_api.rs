use std::collections::BTreeMap;

use k8s_openapi::api::core::v1::{
    DownwardAPIProjection, DownwardAPIVolumeFile, ObjectFieldSelector, PodSpec,
    ProjectedVolumeSource, ServiceAccountTokenProjection, Volume, VolumeProjection,
};

use super::mount;

const VOLUME: &str = "mwc-ports";
const ENDPOINT: &str = "workspace.memeloop.dev/port-api-endpoint";
const GUIDE: &str = "workspace.memeloop.dev/port-api-guide";
const GUIDE_MD: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/src/assets/workspace-ports-guide.md"
));

pub(super) fn configure(
    spec: &mut PodSpec,
    annotations: &mut BTreeMap<String, String>,
    endpoint: &str,
) {
    annotations.insert(ENDPOINT.to_owned(), endpoint.to_owned());
    annotations.insert(GUIDE.to_owned(), GUIDE_MD.to_owned());
    spec.volumes.get_or_insert_default().push(Volume {
        name: VOLUME.to_owned(),
        projected: Some(ProjectedVolumeSource {
            // The login user is not necessarily the container's root user.
            default_mode: Some(0o444),
            sources: Some(vec![
                VolumeProjection {
                    service_account_token: Some(ServiceAccountTokenProjection {
                        audience: Some("mwc-workspace-ports".to_owned()),
                        expiration_seconds: Some(600),
                        path: "token".to_owned(),
                    }),
                    ..VolumeProjection::default()
                },
                VolumeProjection {
                    downward_api: Some(DownwardAPIProjection {
                        items: Some(vec![
                            annotation_file("endpoint", ENDPOINT),
                            annotation_file("guide.md", GUIDE),
                        ]),
                    }),
                    ..VolumeProjection::default()
                },
            ]),
        }),
        ..Volume::default()
    });
    spec.containers[0]
        .volume_mounts
        .get_or_insert_default()
        .push(mount(VOLUME, "/var/run/mwc-ports", true));
}

fn annotation_file(path: &str, annotation: &str) -> DownwardAPIVolumeFile {
    DownwardAPIVolumeFile {
        path: path.to_owned(),
        field_ref: Some(ObjectFieldSelector {
            api_version: Some("v1".to_owned()),
            field_path: format!("metadata.annotations['{annotation}']"),
        }),
        ..DownwardAPIVolumeFile::default()
    }
}
