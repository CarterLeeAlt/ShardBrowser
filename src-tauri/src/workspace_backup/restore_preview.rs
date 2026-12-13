use super::{directory_exists, metadata_file, Summary};
use crate::{extension_sync, extensions, profile};
use anyhow::Result;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::{fs, path::Path};

#[derive(Default)]
pub(super) struct ArchiveResources {
    pub templates: BTreeMap<String, Value>,
    pub extensions: BTreeMap<String, ArchiveExtension>,
}

#[derive(Default)]
pub(super) struct ArchiveExtension {
    pub name: Option<String>,
    pub version: Option<String>,
    pub profiles: usize,
    pub browser_profiles: HashSet<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Template {
    name: String,
    file: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TemplateDifference {
    #[serde(flatten)]
    template: Template,
    fields: Vec<FieldDifference>,
}

#[derive(Serialize)]
struct FieldDifference {
    path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    local: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    backup: Option<Value>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ExtensionChoice {
    id: String,
    name: String,
    local_version: Option<String>,
    backup_version: Option<String>,
    affected_profiles: usize,
    browser_profiles: usize,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct ResourceChoices {
    template_differences: Vec<TemplateDifference>,
    skipped_templates: Vec<Template>,
    extensions: Vec<ExtensionChoice>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RestorePreview {
    #[serde(flatten)]
    pub summary: Summary,
    #[serde(flatten)]
    resources: ResourceChoices,
    pub confirmation: String,
}

impl RestorePreview {
    pub(super) fn build(summary: Summary, archive: ArchiveResources, root: &Path) -> Result<Self> {
        let mut resources = ResourceChoices::default();
        let templates = root.join("fingerprints");
        directory_exists(&templates)?;
        for (file, archived) in archive.templates {
            let path = templates.join(&file);
            let local = super::path_metadata(&path)?
                .map(|_| -> Result<Value> { Ok(serde_json::from_slice(&metadata_file(&path)?)?) })
                .transpose()?;
            let name = local
                .as_ref()
                .and_then(template_name)
                .or_else(|| template_name(&archived));
            let template = Template {
                name: name
                    .unwrap_or_else(|| file.trim_end_matches(".json"))
                    .to_owned(),
                file,
            };
            if let Some(local) = local {
                let mut fields = Vec::new();
                compare_fields("", Some(&local), Some(&archived), &mut fields);
                if !fields.is_empty() {
                    resources
                        .template_differences
                        .push(TemplateDifference { template, fields });
                }
            } else {
                resources.skipped_templates.push(template);
            }
        }
        for (id, archived) in archive.extensions {
            let path = root.join("extensions").join(&id);
            let local = if directory_exists(&path)? {
                extensions::read_entry(&id, &path).ok()
            } else {
                None
            };
            let name = local
                .as_ref()
                .map(|entry| entry.name.as_str())
                .filter(|name| !name.is_empty())
                .or_else(|| extension_sync::default_label(&id))
                .or_else(|| {
                    archived
                        .name
                        .as_deref()
                        .filter(|name| !name.is_empty() && !name.starts_with("__MSG_"))
                })
                .unwrap_or(&id)
                .to_owned();
            resources.extensions.push(ExtensionChoice {
                id,
                name,
                local_version: local.map(|entry| entry.version),
                backup_version: archived.version,
                affected_profiles: archived.profiles,
                browser_profiles: archived.browser_profiles.len(),
            });
        }
        let confirmation = format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&(&summary, &resources))?)
        );
        Ok(Self {
            summary,
            resources,
            confirmation,
        })
    }

    pub(super) fn remove_unavailable_extension_selections(&self, stage: &Path) -> Result<()> {
        let unavailable: HashSet<&str> = self
            .resources
            .extensions
            .iter()
            .filter(|entry| entry.local_version.is_none() && entry.affected_profiles > 0)
            .map(|entry| entry.id.as_str())
            .collect();
        if unavailable.is_empty() {
            return Ok(());
        }
        for entry in fs::read_dir(stage.join("profiles"))? {
            let path = entry?.path();
            let mut stored: profile::StoredProfile =
                serde_json::from_slice(&metadata_file(&path)?)?;
            let before = stored.meta.extensions.len();
            stored
                .meta
                .extensions
                .retain(|id| !unavailable.contains(id.as_str()));
            if before != stored.meta.extensions.len() {
                fs::write(path, serde_json::to_vec(&stored)?)?;
            }
        }
        Ok(())
    }
}

fn template_name(value: &Value) -> Option<&str> {
    value["label"]
        .as_str()
        .or_else(|| value["name"].as_str())
        .filter(|name| !name.is_empty())
}

fn compare_fields(
    path: &str,
    local: Option<&Value>,
    backup: Option<&Value>,
    differences: &mut Vec<FieldDifference>,
) {
    if local == backup {
        return;
    }
    if let (Some(Value::Object(local)), Some(Value::Object(backup))) = (local, backup) {
        let keys: BTreeSet<_> = local.keys().chain(backup.keys()).collect();
        for key in keys {
            // JSON Pointer identifies field names containing dots, slashes or tildes.
            let component = key.replace('~', "~0").replace('/', "~1");
            compare_fields(
                &format!("{path}/{component}"),
                local.get(key),
                backup.get(key),
                differences,
            );
        }
    } else {
        differences.push(FieldDifference {
            path: path.to_owned(),
            local: local.cloned(),
            backup: backup.cloned(),
        });
    }
}
