// User-managed Fingerprint Library.
//
// Each entry is a full FingerprintConfig JSON stored under
// `$CONFIG/shardx-launcher/fingerprints/<id>.json`.  The GPU select in
// the profile editor pulls its options from here — i.e. the user can
// curate which GPUs/devices show up by importing their own JSON files
// (or by deleting bundled ones).
//
// On first run we seed the directory with the bundled gpu presets so
// the launcher is usable out of the box.

use crate::store;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs;
use std::path::PathBuf;

/// One row in the library UI; also what the profile editor uses to
/// populate the GPU select.  `payload` is the verbatim FingerprintConfig
/// (without the `_meta` envelope launcher profiles use).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibraryEntry {
    pub id: String,
    pub label: String,
    pub platform: String,
    pub chrome: String,
    pub gpu: String,
    pub tag_color: String,
    /// True for the bundled starter set — UI marks them so the user
    /// knows they can re-seed by deleting/reimporting.
    #[serde(default)]
    pub builtin: bool,
    /// Full FingerprintConfig JSON.  Stored inline so the frontend can
    /// preview it and the profile editor can read derived fields
    /// (screen, platform, webgl) without a second round-trip.
    pub payload: Value,
    #[serde(default)]
    pub issues: Vec<String>,
}

fn safe_id(id: &str) -> Result<String> {
    if id.is_empty()
        || !id
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
    {
        anyhow::bail!("invalid fingerprint id");
    }
    Ok(id.to_string())
}

fn path_for(id: &str) -> Result<PathBuf> {
    let id = safe_id(id)?;
    Ok(store::fingerprints_dir()?.join(format!("{id}.json")))
}

/// Seed the library with the bundled GPU presets on the first call
fn tag_color_for(platform: &str) -> String {
    match platform {
        "macOS" => "#8b5cf6".into(),
        "Windows" => "#5dade2".into(),
        "Linux" => "#4ade80".into(),
        _ => "#a78bfa".into(),
    }
}

pub fn list_all() -> Result<Vec<LibraryEntry>> {
    // Pure filesystem read.  Everything in
    //   $CONFIG/shardx-launcher/fingerprints/*.json
    // becomes a library entry, no matter how it got there — UI
    // imports, drag-and-drop, or the user dumping files in by hand.
    // No bundled set, no compile-time tables, no "builtin" concept.
    let dir = store::fingerprints_dir()?;
    let mut out = Vec::new();
    let runtime = crate::runtime::IdentityRuntime::installed();
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        if entry.path().extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        out.push(read_template(&entry.path(), runtime.as_ref())?);
    }
    out.sort_by(|a, b| a.label.cmp(&b.label));
    Ok(out)
}

pub(crate) fn read_template(
    path: &std::path::Path,
    runtime: Option<&crate::runtime::IdentityRuntime>,
) -> Result<LibraryEntry> {
    let id = path
        .file_stem()
        .and_then(|id| id.to_str())
        .unwrap_or("imported");
    let body =
        fs::read_to_string(path).with_context(|| format!("Read template {}", path.display()))?;
    let mut entry = match serde_json::from_str::<Value>(&body) {
        Ok(document) => {
            let payload = document.get("payload").unwrap_or(&document);
            let mut entry = wrap_payload(id, payload, runtime);
            if let Some(declared) = document.get("platform").and_then(Value::as_str) {
                if declared != entry.platform {
                    entry.issues.push(format!(
                        "platform: {declared} · navigator.platform: {}",
                        entry.platform
                    ));
                }
            }
            entry
        }
        Err(error) => {
            let mut entry = wrap_payload(id, &Value::Null, runtime);
            entry.issues = vec![format!("JSON: {error}")];
            entry
        }
    };
    if safe_id(id).is_err() {
        entry.issues.push(format!("id: {id}"));
    }
    Ok(entry)
}

/// Pull a label / platform / chrome / GPU description out of a raw
/// FingerprintConfig.  Used both at import time and when listing
/// bare-JSON files in the library dir.
fn wrap_payload(
    id: &str,
    payload: &Value,
    runtime: Option<&crate::runtime::IdentityRuntime>,
) -> LibraryEntry {
    let mut payload = payload.clone();
    let mut issues = vec![];
    if let Some(config) = payload.as_object_mut() {
        crate::template_validation::remove_unsupported_fields(config);
        issues = crate::template_validation::template_errors(config);
        if issues.is_empty() {
            if let Some(runtime) = runtime {
                runtime.normalize(config);
                if runtime.uses_audited_windows_engine() {
                    crate::template_validation::remove_unavailable_graphics(config);
                }
            }
        }
    } else {
        issues.push("JSON: expected a template object".into());
    }
    let p = &payload;
    let label = p
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or(id)
        .to_string();
    let platform = p
        .get("navigator")
        .and_then(|n| n.get("platform"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let chrome = p
        .get("client_hints")
        .and_then(|c| c.get("brand_version"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let gpu = p
        .get("webgl")
        .and_then(|w| w.get("renderer"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    LibraryEntry {
        id: id.to_string(),
        label,
        platform: platform.clone(),
        chrome,
        gpu,
        tag_color: tag_color_for(&platform),
        builtin: false,
        payload,
        issues,
    }
}

pub fn get(id: &str) -> Result<Option<LibraryEntry>> {
    let path = path_for(id)?;
    if !path.try_exists()? {
        return Ok(None);
    }
    let runtime = crate::runtime::IdentityRuntime::installed();
    let entry = read_template(&path, runtime.as_ref())?;
    anyhow::ensure!(
        entry.issues.is_empty(),
        "{} ({}) · {}",
        entry.label,
        entry.platform,
        entry.issues.join("; ")
    );
    Ok(Some(entry))
}

pub(crate) fn check_profile_binding(
    id: &str,
    config: &serde_json::Map<String, Value>,
) -> Result<()> {
    let template = get(id)?.with_context(|| format!("Unknown template {id}"))?;
    let platform = config
        .get("navigator")
        .and_then(|value| value.get("platform"))
        .and_then(Value::as_str);
    anyhow::ensure!(
        platform == Some(template.platform.as_str()),
        "Template {} is for {}. The profile platform is {}.",
        template.label,
        template.platform,
        platform.unwrap_or("empty")
    );
    Ok(())
}

/// Import a raw FingerprintConfig JSON.  Accepts the user's text and
/// returns the saved entry.  If `id` is empty a slug is derived from
/// `payload.name` (or a UUID if no name).
pub fn import(json_text: &str, id_hint: Option<String>) -> Result<LibraryEntry> {
    let payload: Value =
        serde_json::from_str(json_text).context("not a valid JSON FingerprintConfig")?;
    let raw_id = id_hint.filter(|s| !s.trim().is_empty()).unwrap_or_else(|| {
        payload
            .get("name")
            .and_then(|v| v.as_str())
            .map(slugify)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
    });
    let id = ensure_unique_id(&raw_id)?;
    let runtime = crate::runtime::IdentityRuntime::installed();
    let entry = wrap_payload(&id, &payload, runtime.as_ref());
    anyhow::ensure!(
        entry.issues.is_empty(),
        "{} ({}) · {}",
        entry.label,
        entry.platform,
        entry.issues.join("; ")
    );
    let path = path_for(&id)?;
    crate::store::atomic_write(&path, serde_json::to_string_pretty(&entry)?.as_bytes())?;
    Ok(entry)
}

fn slugify(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if c == ' ' || c == '_' || c == '-' || c == '.' {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        uuid::Uuid::new_v4().to_string()
    } else {
        trimmed
    }
}

fn ensure_unique_id(base: &str) -> Result<String> {
    let dir = store::fingerprints_dir()?;
    if !dir.join(format!("{base}.json")).exists() {
        return Ok(base.into());
    }
    for n in 2..1000 {
        let cand = format!("{base}-{n}");
        if !dir.join(format!("{cand}.json")).exists() {
            return Ok(cand);
        }
    }
    Ok(format!("{base}-{}", uuid::Uuid::new_v4()))
}

pub fn delete(id: &str) -> Result<()> {
    let path = path_for(id)?;
    if path.exists() {
        fs::remove_file(path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_library_checks_optional_fields_and_platform_conflicts() {
        let _store = store::TestStore::new();
        let valid = serde_json::json!({
            "name": "Linux example",
            "navigator": {
                "platform": "Linux",
                "platform_value": "Linux x86_64",
                "platform_version": "6.1.0",
                "user_agent": "Mozilla/5.0 (X11; Linux x86_64) Chrome/158.0.0.0",
            },
            "client_hints": { "platform_version": "6.1.0", "brand_version": "158" }
        });
        let entry = import(&valid.to_string(), Some("linux-valid".into())).unwrap();
        assert!(entry
            .payload
            .pointer("/client_hints/platform_version")
            .is_none());
        assert!(entry
            .payload
            .pointer("/navigator/platform_version")
            .is_none());

        let mut invalid = valid;
        invalid["navigator"]["platform"] = "Windows".into();
        assert!(import(&invalid.to_string(), Some("invalid".into())).is_err());
        fs::write(path_for("invalid").unwrap(), invalid.to_string()).unwrap();
        let list = list_all().unwrap();
        assert!(list
            .iter()
            .any(|entry| entry.id == "invalid" && !entry.issues.is_empty()));
        assert!(get("invalid").is_err());
    }

    #[test]
    #[ignore = "requires SHARDX_TEST_TEMPLATE_DIR pointing to installed runtime templates"]
    fn validate_installed_template_library() {
        let source = PathBuf::from(std::env::var_os("SHARDX_TEST_TEMPLATE_DIR").unwrap());
        let runtime = crate::runtime::IdentityRuntime::bundled_for_test();
        let output = std::env::var_os("SHARDX_TEST_TEMPLATE_OUTPUT").map(PathBuf::from);
        let mut count = 0;
        let mut invalid = 0;
        for file in fs::read_dir(source).unwrap() {
            let file = file.unwrap();
            if file.path().extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            count += 1;
            let entry = read_template(&file.path(), Some(&runtime)).unwrap();
            if entry.issues.is_empty() {
                if let Some(output) = &output {
                    fs::write(
                        output.join(file.file_name()),
                        serde_json::to_vec(&entry.payload).unwrap(),
                    )
                    .unwrap();
                }
            } else {
                invalid += 1;
                println!("{}: {}", entry.id, entry.issues.join(" · "));
            }
        }
        assert!(count > 0);
        println!(
            "{count} templates: {} usable, {invalid} unavailable",
            count - invalid
        );
    }
}
