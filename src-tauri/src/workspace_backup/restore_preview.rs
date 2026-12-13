use super::{directory_exists, metadata_file, ArchiveContents, Summary};
use crate::{extension_sync, extensions, portable_login, profile, profile_backup};
use anyhow::Result;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::{fs, io, path::Path};

#[derive(Clone, Debug, Serialize)]
pub(super) struct ProfileReference {
    id: String,
    name: String,
}

impl ProfileReference {
    pub(super) fn new(stored: &profile::StoredProfile) -> Self {
        Self {
            id: stored.meta.id.clone(),
            name: stored
                .config
                .get("name")
                .and_then(serde_json::Value::as_str)
                .filter(|name| !name.trim().is_empty())
                .unwrap_or(&stored.meta.id)
                .to_owned(),
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "action", rename_all = "camelCase")]
enum ExtensionAction {
    Local { version: String },
    Install { version: String },
    Disable { reason: &'static str },
}

#[derive(Debug, Serialize)]
struct ExtensionChoice {
    id: String,
    name: String,
    profiles: Vec<ProfileReference>,
    #[serde(flatten)]
    action: ExtensionAction,
}

#[derive(Debug, Serialize)]
pub(super) struct LoginWarning {
    #[serde(flatten)]
    profile: ProfileReference,
    reason: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RestorePreview {
    #[serde(flatten)]
    pub summary: Summary,
    pub(super) login_warnings: Vec<LoginWarning>,
    extensions: Vec<ExtensionChoice>,
    pub confirmation: String,
}

impl RestorePreview {
    pub(super) fn build(contents: ArchiveContents, root: &Path, stage: &Path) -> Result<Self> {
        let ArchiveContents {
            summary,
            extension_references,
            profiles,
            login_files,
        } = contents;
        let check_login = portable_login::backup_launch_check(root);
        let user_data = stage.join("user-data");
        let mut login_warnings = profiles
            .into_values()
            .filter_map(|(profile, _)| {
                let reason = match &check_login {
                    Ok(check) => check(
                        &user_data.join(&profile.id),
                        login_files.contains(&profile.id),
                    )
                    .err()?
                    .to_string(),
                    Err(error) => error.to_string(),
                };
                Some(LoginWarning { profile, reason })
            })
            .collect::<Vec<_>>();
        login_warnings.sort_by(|left, right| {
            (&left.profile.name, &left.profile.id).cmp(&(&right.profile.name, &right.profile.id))
        });
        let library = root.join("extensions");
        if !extension_references.is_empty() {
            directory_exists(&library)?;
        }
        let mut extensions = Vec::with_capacity(extension_references.len());
        for (id, mut profiles) in extension_references {
            profiles.sort_by(|left, right| (&left.name, &left.id).cmp(&(&right.name, &right.id)));
            let (entry, action) = match read_package(&id, &library.join(&id))? {
                Package::Valid(entry) => {
                    let action = ExtensionAction::Local { version: entry.version.clone() };
                    (Some(entry), action)
                }
                Package::Invalid => (None, ExtensionAction::Disable {
                    reason: "The installed extension is damaged or unsupported.",
                }),
                Package::Missing => match read_package(&id, &stage.join("extensions").join(&id))? {
                    Package::Valid(entry) => {
                        let action = ExtensionAction::Install { version: entry.version.clone() };
                        (Some(entry), action)
                    }
                    Package::Invalid => (None, ExtensionAction::Disable {
                        reason: "The extension package in the backup is damaged or unsupported.",
                    }),
                    Package::Missing => (None, ExtensionAction::Disable {
                        reason: "The extension is missing locally and the backup contains no package for it.",
                    }),
                },
            };
            let name = entry
                .as_ref()
                .map(|entry| entry.name.as_str())
                .filter(|name| !name.is_empty() && !name.starts_with("__MSG_"))
                .or_else(|| extension_sync::default_label(&id))
                .unwrap_or(&id)
                .to_owned();
            extensions.push(ExtensionChoice {
                id,
                name,
                profiles,
                action,
            });
        }
        let confirmation = format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&(
                &summary,
                &extensions,
                &login_warnings
            ))?)
        );
        Ok(Self {
            summary,
            login_warnings,
            extensions,
            confirmation,
        })
    }

    pub(super) fn extension_moves(&self, root: &Path, stage: &Path) -> Vec<profile::FileMove> {
        self.extensions
            .iter()
            .filter(|entry| matches!(entry.action, ExtensionAction::Install { .. }))
            .map(|entry| profile::FileMove {
                from: stage.join("extensions").join(&entry.id),
                to: root.join("extensions").join(&entry.id),
            })
            .collect()
    }

    pub(super) fn remove_unavailable_extension_selections(&self, stage: &Path) -> Result<()> {
        let unavailable: HashSet<&str> = self
            .extensions
            .iter()
            .filter(|entry| matches!(entry.action, ExtensionAction::Disable { .. }))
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

enum Package {
    Missing,
    Invalid,
    Valid(extensions::ExtensionEntry),
}

fn read_package(id: &str, path: &Path) -> Result<Package> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Package::Missing),
        Err(error) => return Err(error.into()),
    };
    if !metadata.is_dir() || profile_backup::is_link_or_reparse_point(&metadata) {
        return Ok(Package::Invalid);
    }
    // Validate the tree before reading a manifest or its localization files.
    let package = extensions::tree_files(path).and_then(|_| extensions::read_entry(id, path));
    Ok(package.map_or(Package::Invalid, Package::Valid))
}
