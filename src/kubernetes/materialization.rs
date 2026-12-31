use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

use base64::{Engine, engine::general_purpose::STANDARD};
use k8s_openapi::{
    ByteString,
    api::core::v1::{ConfigMap, Secret},
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::injections::{
    InjectionKind, InjectionScope, InjectionValue, ResolvedInjection, ResolvedInjectionSummary,
};
use crate::workspace_runtime::WorkspaceRuntimeIdentityError;
use crate::workspace_runtime::WorkspaceRuntimeNames;

use super::namespaced_metadata;

mod dictionary;

#[derive(Debug)]
pub struct InjectionMaterialization {
    pub environment_secret: Secret,
    pub environment_config_map: ConfigMap,
    pub file_secret: Secret,
    pub file_config_map: ConfigMap,
    pub environment_targets: BTreeSet<String>,
    pub provenance: Vec<ResolvedInjectionSummary>,
}

impl InjectionMaterialization {
    pub(crate) fn compressed_config_files(&self) -> Result<ConfigMap, MaterializationError> {
        dictionary::compress(&self.file_config_map)
    }

    pub(super) fn is_config_file_key(&self, key: &str) -> bool {
        let Some(index) = key.strip_prefix("file-").and_then(|s| s.parse().ok()) else {
            return false;
        };
        // File slots use the original resolved order, including environment and secret entries.
        key == file_data_key(index)
            && self
                .provenance
                .get(index)
                .is_some_and(|entry| entry.kind == InjectionKind::ConfigFile && !entry.sensitive)
    }
}

fn file_data_key(index: usize) -> String {
    format!("file-{index:04}")
}

#[derive(Debug, Serialize)]
struct FileManifest {
    version: u8,
    files: Vec<FileManifestEntry>,
}

#[derive(Debug, Serialize)]
struct FileManifestEntry {
    key: String,
    kind: InjectionKind,
    target: String,
    source: InjectionScope,
    object: &'static str,
    data_key: String,
    mode: Option<u32>,
    owner: Option<String>,
    group: Option<String>,
}

#[derive(Debug, Serialize)]
struct EnvironmentManifest {
    version: u8,
    environment: Vec<EnvironmentManifestEntry>,
}

#[derive(Debug, Serialize)]
struct EnvironmentManifestEntry {
    name: String,
    source: InjectionScope,
    object: &'static str,
    data_key: String,
}

#[derive(Default)]
struct MaterializedData {
    secret_environment: BTreeMap<String, ByteString>,
    config_environment: BTreeMap<String, String>,
    secret_files: BTreeMap<String, ByteString>,
    config_files: BTreeMap<String, String>,
    config_binary_files: BTreeMap<String, ByteString>,
    targets: BTreeSet<String>,
    environment_targets: BTreeSet<String>,
    files: Vec<FileManifestEntry>,
    environment: Vec<EnvironmentManifestEntry>,
}

impl MaterializedData {
    fn insert(
        &mut self,
        index: usize,
        resolved: &ResolvedInjection,
    ) -> Result<(), MaterializationError> {
        let item = &resolved.item;
        if !self.targets.insert(item.target.clone()) {
            return Err(MaterializationError::DuplicateTarget(item.target.clone()));
        }
        let value = decode_value(&item.value)?;
        match item.kind {
            InjectionKind::EnvironmentVariable => self.insert_environment(index, resolved, value),
            InjectionKind::SecretFile | InjectionKind::ConfigFile | InjectionKind::SshPublicKey => {
                self.insert_file(index, resolved, value)
            }
        }
    }

    fn insert_environment(
        &mut self,
        index: usize,
        resolved: &ResolvedInjection,
        value: Vec<u8>,
    ) -> Result<(), MaterializationError> {
        let item = &resolved.item;
        validate_environment_name(&item.target)?;
        let text = String::from_utf8(value.clone())
            .map_err(|_| MaterializationError::EnvironmentMustBeUtf8)?;
        if text.chars().any(char::is_control) {
            return Err(MaterializationError::EnvironmentContainsControl);
        }
        // The image owns its Rust toolchain home, including the value inherited by SSH.
        if item.target == "RUSTUP_HOME" {
            return Ok(());
        }
        let data_key = format!("env-{index:04}");
        if item.sensitive {
            self.secret_environment
                .insert(item.target.clone(), ByteString(value.clone()));
            self.secret_files
                .insert(data_key.clone(), ByteString(value));
        } else {
            self.config_environment
                .insert(item.target.clone(), text.clone());
            self.config_files.insert(data_key.clone(), text);
        }
        self.environment_targets.insert(item.target.clone());
        self.environment.push(EnvironmentManifestEntry {
            name: item.target.clone(),
            source: resolved.source,
            object: if item.sensitive {
                "secret"
            } else {
                "config_map"
            },
            data_key,
        });
        Ok(())
    }

    fn insert_file(
        &mut self,
        index: usize,
        resolved: &ResolvedInjection,
        value: Vec<u8>,
    ) -> Result<(), MaterializationError> {
        let item = &resolved.item;
        validate_absolute_path(&item.target)?;
        let data_key = file_data_key(index);
        let use_secret = item.sensitive || item.kind == InjectionKind::SecretFile;
        if use_secret {
            self.secret_files
                .insert(data_key.clone(), ByteString(value));
        } else if let Ok(text) = String::from_utf8(value.clone()) {
            self.config_files.insert(data_key.clone(), text);
        } else {
            self.config_binary_files
                .insert(data_key.clone(), ByteString(value));
        }
        self.files.push(FileManifestEntry {
            key: item.key.clone(),
            kind: item.kind,
            target: item.target.clone(),
            source: resolved.source,
            object: if use_secret { "secret" } else { "config_map" },
            data_key,
            mode: item.file_mode,
            owner: item.owner.clone(),
            group: item.group.clone(),
        });
        Ok(())
    }
}

pub(super) fn build(
    runtime: &WorkspaceRuntimeNames,
    labels: &BTreeMap<String, String>,
    resolved: &[ResolvedInjection],
) -> Result<InjectionMaterialization, MaterializationError> {
    let mut data = MaterializedData::default();
    for (index, item) in resolved.iter().enumerate() {
        data.insert(index, item)?;
    }
    // Only generated projection slots, in manifest order. Never copy key bytes or user paths.
    let mut ssh_slots = String::new();
    for file in &data.files {
        if file.kind == InjectionKind::SshPublicKey {
            let _ = writeln!(ssh_slots, "{}\t{}", file.object, file.data_key);
        }
    }
    let files = serde_json::to_string(&FileManifest {
        version: 1,
        files: data.files,
    })?;
    let environment = serde_json::to_string(&EnvironmentManifest {
        version: 1,
        environment: data.environment,
    })?;
    // ConfigMap and Secret mounts update independently. Hash the public layout only:
    // old values for the same slot are safe, values from a different layout are not.
    let layout = format!(
        "{:x}",
        Sha256::new()
            .chain_update(files.as_bytes())
            .chain_update(b"\0")
            .chain_update(environment.as_bytes())
            .finalize()
    );
    data.secret_files.insert(
        "injection-layout".to_owned(),
        ByteString(layout.as_bytes().to_vec()),
    );
    data.config_files
        .insert("injection-layout".to_owned(), layout);
    data.config_files
        .insert("workspace-files.json".to_owned(), files);
    data.config_files
        .insert("workspace-environment.json".to_owned(), environment);
    if !ssh_slots.is_empty() {
        // The optional index must not push a valid ConfigMap over Kubernetes' 1 MiB limit.
        let bytes = data.config_files.values().map(String::len).sum::<usize>()
            + data
                .config_binary_files
                .values()
                .map(|v| v.0.len())
                .sum::<usize>();
        if bytes + ssh_slots.len() <= 1024 * 1024 {
            data.config_files
                .insert("ssh-key-slots".to_owned(), ssh_slots);
        }
    }

    Ok(InjectionMaterialization {
        environment_secret: Secret {
            metadata: namespaced_metadata(
                &runtime.resources.environment_secret,
                &runtime.namespace,
                labels,
            ),
            data: Some(data.secret_environment),
            type_: Some("Opaque".to_owned()),
            ..Secret::default()
        },
        environment_config_map: ConfigMap {
            metadata: namespaced_metadata(
                &runtime.resources.environment_config_map,
                &runtime.namespace,
                labels,
            ),
            data: Some(data.config_environment),
            ..ConfigMap::default()
        },
        file_secret: Secret {
            metadata: namespaced_metadata(
                &runtime.resources.files_secret,
                &runtime.namespace,
                labels,
            ),
            data: Some(data.secret_files),
            type_: Some("Opaque".to_owned()),
            ..Secret::default()
        },
        file_config_map: ConfigMap {
            metadata: namespaced_metadata(
                &runtime.resources.files_config_map,
                &runtime.namespace,
                labels,
            ),
            data: Some(data.config_files),
            binary_data: Some(data.config_binary_files),
            ..ConfigMap::default()
        },
        environment_targets: data.environment_targets,
        provenance: resolved.iter().map(ResolvedInjection::summary).collect(),
    })
}

fn decode_value(value: &InjectionValue) -> Result<Vec<u8>, MaterializationError> {
    match value {
        InjectionValue::Utf8(value) => Ok(value.as_bytes().to_vec()),
        InjectionValue::Base64(value) => STANDARD
            .decode(value)
            .map_err(|_| MaterializationError::InvalidBase64),
    }
}

fn validate_environment_name(name: &str) -> Result<(), MaterializationError> {
    let mut characters = name.chars();
    let Some(first) = characters.next() else {
        return Err(MaterializationError::InvalidEnvironmentName(
            name.to_owned(),
        ));
    };
    if !(first == '_' || first.is_ascii_alphabetic())
        || !characters.all(|character| character == '_' || character.is_ascii_alphanumeric())
    {
        return Err(MaterializationError::InvalidEnvironmentName(
            name.to_owned(),
        ));
    }
    Ok(())
}

fn validate_absolute_path(path: &str) -> Result<(), MaterializationError> {
    if !path.starts_with('/') || path.split('/').any(|component| component == "..") {
        return Err(MaterializationError::InvalidTargetPath(path.to_owned()));
    }
    Ok(())
}

#[derive(Debug, Error)]
pub enum MaterializationError {
    #[error(transparent)]
    Config(#[from] crate::config::ConfigError),
    #[error(transparent)]
    RuntimeIdentity(#[from] WorkspaceRuntimeIdentityError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("injection contains invalid Base64")]
    InvalidBase64,
    #[error("environment variables must be UTF-8")]
    EnvironmentMustBeUtf8,
    #[error("environment variables must not contain control characters")]
    EnvironmentContainsControl,
    #[error("invalid environment variable name {0}")]
    InvalidEnvironmentName(String),
    #[error("injection target path must be absolute without parent traversal: {0}")]
    InvalidTargetPath(String),
    #[error("multiple resolved injections target {0}")]
    DuplicateTarget(String),
    #[error("file injection manifest is invalid")]
    InvalidFileManifest,
}

#[cfg(test)]
mod tests;
