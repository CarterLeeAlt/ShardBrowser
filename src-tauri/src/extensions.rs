//! Portable, immutable local extension library. Manifest keys fix Chrome IDs
//! across directory moves; profiles own only their selected library IDs.
use crate::{profile, store};
use anyhow::{bail, ensure, Context, Result};
use base64::Engine;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

pub(crate) const MAX_PACKAGE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_FILES: usize = 20_000;
const DEFAULT_SELECTION_FILE: &str = "default-extensions.json";
const RUNTIME_DIR_NAME: &str = ".runtime";
const GENERATED_INDEXED_RULESETS_REL: [&str; 2] = ["_metadata", "generated_indexed_rulesets"];
const DNR_SENTINEL_BYTES: &[u8] = b"---------Version=0";
const DNR_HEADER_PREFIX: &[u8] = b"---------Version=";

pub(crate) fn is_generated_indexed_ruleset_parts(parts: &[&str]) -> bool {
    matches!(
        parts,
        [meta, generated, ..]
            if meta.eq_ignore_ascii_case(GENERATED_INDEXED_RULESETS_REL[0])
                && generated.eq_ignore_ascii_case(GENERATED_INDEXED_RULESETS_REL[1])
    )
}

pub(crate) fn default_selection() -> Result<Vec<String>> {
    let path = store::config_root()?.join(DEFAULT_SELECTION_FILE);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("Read {}", path.display())),
    };
    serde_json::from_slice(&bytes).with_context(|| format!("Invalid {}", path.display()))
}

#[derive(Debug, Serialize)]
pub struct ExtensionEntry {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub profile_names: Vec<String>,
    pub trash_count: usize,
    pub error: Option<String>,
    pub usage_error: Option<String>,
}

pub fn validate_id(id: &str) -> Result<()> {
    ensure!(
        id.len() == 32 && id.bytes().all(|c| (b'a'..=b'p').contains(&c)),
        "Invalid extension ID"
    );
    Ok(())
}

pub fn path_for(id: &str) -> Result<PathBuf> {
    validate_id(id)?;
    Ok(library_dir()?.join(id))
}

fn library_dir() -> Result<PathBuf> {
    let root = store::extensions_dir()?;
    check_directory(&root)?;
    Ok(root)
}

fn read_manifest(root: &Path) -> Result<Value> {
    let (path, metadata) = resource_file(root, "manifest.json")?;
    ensure!(
        metadata.len() <= 1024 * 1024,
        "Extension manifest is too large"
    );
    let text = fs::read_to_string(&path).context("Read extension manifest.json")?;
    let manifest: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .context("Invalid extension manifest.json")?;
    ensure!(
        manifest["manifest_version"].as_u64() == Some(3),
        "This browser requires Manifest V3. Import a Manifest V3 extension."
    );
    for field in ["name", "version"] {
        ensure!(
            manifest[field]
                .as_str()
                .is_some_and(|v| !v.trim().is_empty()),
            "Extension manifest is missing {field}"
        );
    }
    Ok(manifest)
}

fn metadata_if_present(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("Inspect {}", path.display())),
    }
}

fn non_link_metadata(path: &Path) -> Result<fs::Metadata> {
    let metadata =
        fs::symlink_metadata(path).with_context(|| format!("Inspect {}", path.display()))?;
    ensure!(
        !crate::profile_backup::is_link_or_reparse_point(&metadata),
        "Extension contains a link: {}",
        path.display()
    );
    Ok(metadata)
}

fn check_directory(path: &Path) -> Result<()> {
    ensure!(
        non_link_metadata(path)?.is_dir(),
        "Not a directory: {}",
        path.display()
    );
    Ok(())
}

fn resource_file(root: &Path, relative: &str) -> Result<(PathBuf, fs::Metadata)> {
    crate::profile_backup::validate_archive_entry_name(relative)
        .with_context(|| format!("Invalid extension resource path {relative:?}"))?;
    ensure!(
        relative.split('/').all(|part| !part.ends_with([' ', '.'])),
        "Invalid extension resource path {relative:?}"
    );
    let (directories, filename) = relative.rsplit_once('/').unwrap_or(("", relative));
    let mut path = root.to_path_buf();
    check_directory(&path)?;
    for directory in directories.split('/').filter(|part| !part.is_empty()) {
        path.push(directory);
        check_directory(&path)?;
    }
    path.push(filename);
    let metadata = non_link_metadata(&path)?;
    ensure!(
        metadata.is_file() && metadata.len() > 0,
        "Missing or empty extension resource: {}",
        path.display()
    );
    Ok((path, metadata))
}

fn manifest_array<'a>(value: Option<&'a Value>, field: &str) -> Result<&'a [Value]> {
    match value {
        Some(value) => value
            .as_array()
            .map(Vec::as_slice)
            .with_context(|| format!("Extension manifest {field} must be an array")),
        None => Ok(&[]),
    }
}

fn static_ruleset_paths(manifest: &Value) -> Result<Vec<&str>> {
    manifest_array(
        manifest["declarative_net_request"].get("rule_resources"),
        "rule_resources",
    )?
    .iter()
    .map(|resource| {
        resource["path"]
            .as_str()
            .context("Extension static ruleset must declare a path")
    })
    .collect()
}

fn id_from_key(key: &[u8]) -> String {
    Sha256::digest(key)[..16]
        .iter()
        .flat_map(|b| [char::from(b'a' + (b >> 4)), char::from(b'a' + (b & 15))])
        .collect()
}

fn manifest_key(manifest: &Value) -> Result<Option<Vec<u8>>> {
    manifest
        .get("key")
        .map(|key| {
            let key = key.as_str().context("Extension key must be a string")?;
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(key.split_whitespace().collect::<String>())
                .context("Invalid extension key")?;
            ensure!(!decoded.is_empty(), "Extension key is empty");
            Ok(decoded)
        })
        .transpose()
}

fn new_public_key() -> Result<Vec<u8>> {
    use ring::signature::{Ed25519KeyPair, KeyPair};
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
        .map_err(|_| anyhow::anyhow!("Generate extension identity"))?;
    let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref())
        .map_err(|_| anyhow::anyhow!("Read generated extension identity"))?;
    // RFC 8410 SubjectPublicKeyInfo; only the public key is retained.
    let mut der = vec![0x30, 0x2a, 0x30, 5, 6, 3, 0x2b, 0x65, 0x70, 3, 0x21, 0];
    der.extend_from_slice(pair.public_key().as_ref());
    Ok(der)
}

fn varint(bytes: &[u8], cursor: &mut usize) -> Result<u64> {
    let mut result = 0u64;
    for shift in (0..64).step_by(7) {
        let byte = *bytes.get(*cursor).context("Truncated CRX header")?;
        *cursor += 1;
        ensure!(shift != 63 || byte <= 1, "Invalid CRX varint");
        result |= u64::from(byte & 127) << shift;
        if byte & 128 == 0 {
            return Ok(result);
        }
    }
    bail!("Invalid CRX varint")
}

fn protobuf_fields(bytes: &[u8]) -> Result<Vec<(u64, &[u8])>> {
    let mut cursor = 0;
    let mut fields = Vec::new();
    while cursor < bytes.len() {
        let tag = varint(bytes, &mut cursor)?;
        match tag & 7 {
            0 => {
                varint(bytes, &mut cursor)?;
            }
            1 => {
                cursor = cursor.checked_add(8).context("CRX overflow")?;
            }
            5 => {
                cursor = cursor.checked_add(4).context("CRX overflow")?;
            }
            2 => {
                let size = usize::try_from(varint(bytes, &mut cursor)?)?;
                let end = cursor.checked_add(size).context("CRX overflow")?;
                fields.push((
                    tag >> 3,
                    bytes.get(cursor..end).context("Truncated CRX field")?,
                ));
                cursor = end;
            }
            _ => bail!("Unsupported CRX wire type"),
        }
        ensure!(cursor <= bytes.len(), "Truncated CRX header");
    }
    Ok(fields)
}

fn archive_payload(bytes: &[u8]) -> Result<(&[u8], Option<Vec<u8>>)> {
    if !bytes.starts_with(b"Cr24") {
        return Ok((bytes, None));
    }
    let word = |at: usize| -> Result<usize> {
        Ok(u32::from_le_bytes(
            bytes
                .get(at..at + 4)
                .context("Truncated CRX header")?
                .try_into()?,
        ) as usize)
    };
    match word(4)? {
        2 => {
            let key_end = 16usize.checked_add(word(8)?).context("CRX overflow")?;
            let offset = key_end.checked_add(word(12)?).context("CRX overflow")?;
            Ok((
                bytes.get(offset..).context("Truncated CRX archive")?,
                Some(
                    bytes
                        .get(16..key_end)
                        .context("Truncated CRX key")?
                        .to_vec(),
                ),
            ))
        }
        3 => {
            let offset = 12usize.checked_add(word(8)?).context("CRX overflow")?;
            let fields = protobuf_fields(bytes.get(12..offset).context("Truncated CRX header")?)?;
            let signed = fields
                .iter()
                .find(|(tag, _)| *tag == 10000)
                .context("CRX identity is missing")?
                .1;
            let signed_fields = protobuf_fields(signed)?;
            let id = signed_fields
                .iter()
                .find(|(tag, _)| *tag == 1)
                .context("CRX ID is missing")?
                .1;
            ensure!(id.len() == 16, "Invalid CRX ID");
            for (_, proof) in fields.iter().filter(|(tag, _)| matches!(tag, 2 | 3)) {
                for (tag, key) in protobuf_fields(proof)? {
                    if tag == 1 && Sha256::digest(key)[..16] == *id {
                        return Ok((
                            bytes.get(offset..).context("Truncated CRX archive")?,
                            Some(key.to_vec()),
                        ));
                    }
                }
            }
            bail!("CRX identity has no matching public key")
        }
        _ => bail!("Unsupported CRX format"),
    }
}

pub(crate) fn tree_files(root: &Path) -> Result<Vec<PathBuf>> {
    fn walk(
        root: &Path,
        path: &Path,
        files: &mut Vec<PathBuf>,
        bytes: &mut u64,
        depth: usize,
    ) -> Result<()> {
        ensure!(depth < 64, "Extension directory nesting is too deep");
        let metadata = non_link_metadata(path)?;
        let relative = path.strip_prefix(root)?;
        if metadata.is_dir() {
            if depth == GENERATED_INDEXED_RULESETS_REL.len()
                && relative
                    .components()
                    .zip(GENERATED_INDEXED_RULESETS_REL)
                    .all(|(part, expected)| part.as_os_str().eq_ignore_ascii_case(expected))
            {
                return Ok(());
            }
            for entry in fs::read_dir(path).with_context(|| format!("Read {}", path.display()))? {
                walk(root, &entry?.path(), files, bytes, depth + 1)?;
            }
        } else {
            ensure!(metadata.is_file(), "Unsupported extension file");
            *bytes = bytes
                .checked_add(metadata.len())
                .context("Extension size overflow")?;
            ensure!(
                *bytes <= MAX_PACKAGE_BYTES && files.len() < MAX_FILES,
                "Extension exceeds the 256 MiB / 20000 file limit"
            );
            files.push(relative.to_path_buf());
        }
        Ok(())
    }
    let mut files = Vec::new();
    walk(root, root, &mut files, &mut 0, 0)?;
    files.sort();
    Ok(files)
}

pub(crate) fn copy_tree(source: &Path, destination: &Path) -> Result<()> {
    materialize_tree(source, destination, &tree_files(source)?, false)
}

fn materialize_tree(
    source: &Path,
    destination: &Path,
    files: &[PathBuf],
    hard_link: bool,
) -> Result<()> {
    fs::create_dir_all(destination).with_context(|| format!("Create {}", destination.display()))?;
    for relative in files {
        let out = destination.join(relative);
        let input = source.join(relative);
        fs::create_dir_all(out.parent().unwrap())
            .with_context(|| format!("Create parent for {}", out.display()))?;
        let in_metadata = relative.components().next().is_some_and(|part| {
            part.as_os_str()
                .eq_ignore_ascii_case(GENERATED_INDEXED_RULESETS_REL[0])
        });
        if !hard_link || in_metadata || fs::hard_link(&input, &out).is_err() {
            fs::copy(&input, &out)
                .with_context(|| format!("Copy {} to {}", input.display(), out.display()))?;
        }
    }
    Ok(())
}

fn unpack(source: &Path, stage: &Path) -> Result<Option<Vec<u8>>> {
    if source.is_dir() {
        copy_tree(source, stage)?;
        return Ok(None);
    }
    ensure!(
        fs::metadata(source)?.len() <= MAX_PACKAGE_BYTES,
        "Extension package exceeds 256 MiB"
    );
    let bytes = fs::read(source)?;
    let (payload, key) = archive_payload(&bytes)?;
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(payload))
        .context("Not a ZIP or CRX extension")?;
    ensure!(
        archive.len() <= MAX_FILES,
        "Extension contains too many files"
    );
    let mut total = 0u64;
    let mut names = HashSet::new();
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        crate::profile_backup::validate_archive_entry_name(entry.name())?;
        ensure!(
            names.insert(entry.name().to_ascii_lowercase()),
            "Duplicate extension archive path"
        );
        ensure!(
            !entry.unix_mode().is_some_and(|m| m & 0o170000 == 0o120000),
            "Extension archive contains a link"
        );
        total = total
            .checked_add(entry.size())
            .context("Extension size overflow")?;
        ensure!(
            total <= MAX_PACKAGE_BYTES,
            "Extension expands beyond 256 MiB"
        );
        let out = stage.join(
            entry
                .enclosed_name()
                .context("Invalid extension archive path")?,
        );
        if entry.is_dir() {
            fs::create_dir_all(out)?;
        } else {
            fs::create_dir_all(out.parent().unwrap())?;
            let expected = entry.size();
            let mut file = fs::File::create(out)?;
            ensure!(
                std::io::copy(&mut entry.by_ref().take(expected + 1), &mut file)? == expected,
                "Invalid extension archive size"
            );
            file.flush()?;
        }
    }
    Ok(key)
}

fn manifest_root(stage: &Path) -> Result<PathBuf> {
    if stage.join("manifest.json").is_file() {
        return Ok(stage.to_path_buf());
    }
    let children = fs::read_dir(stage)?.collect::<std::io::Result<Vec<_>>>()?;
    ensure!(
        children.len() == 1 && children[0].path().join("manifest.json").is_file(),
        "No manifest.json at extension root"
    );
    Ok(children[0].path())
}

pub(crate) fn read_entry(id: &str, root: &Path) -> Result<ExtensionEntry> {
    validate_package_deep(id, root)
}

fn entry_from_manifest(id: &str, root: &Path, manifest: &Value) -> Result<ExtensionEntry> {
    validate_id(id)?;
    let key = manifest_key(manifest)?.context("Extension identity is missing")?;
    ensure!(
        id_from_key(&key) == id,
        "Extension ID does not match its manifest key"
    );
    if let Some(worker) = manifest["background"].get("service_worker") {
        resource_file(
            root,
            worker
                .as_str()
                .context("Extension service_worker must be a path")?,
        )?;
    }
    for script in manifest_array(manifest.get("content_scripts"), "content_scripts")? {
        for field in ["js", "css"] {
            for resource in manifest_array(script.get(field), field)? {
                resource_file(
                    root,
                    resource
                        .as_str()
                        .context("Extension content script must be a path")?,
                )?;
            }
        }
    }
    for ruleset in static_ruleset_paths(manifest)? {
        resource_file(root, ruleset)?;
    }
    let messages = if let Some(locale) = manifest["default_locale"].as_str() {
        ensure!(
            !locale.is_empty()
                && locale
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-')),
            "Invalid extension locale"
        );
        let (path, _) = resource_file(root, &format!("_locales/{locale}/messages.json"))?;
        let bytes = fs::read(&path).with_context(|| format!("Read {}", path.display()))?;
        serde_json::from_slice::<Value>(&bytes)
            .with_context(|| format!("Parse {}", path.display()))?
    } else {
        Value::Null
    };
    let text = |field: &str| {
        let value = manifest[field].as_str().unwrap_or("");
        value
            .strip_prefix("__MSG_")
            .and_then(|v| v.strip_suffix("__"))
            .and_then(|key| messages[key]["message"].as_str())
            .unwrap_or(value)
            .to_string()
    };
    Ok(ExtensionEntry {
        id: id.into(),
        name: text("name"),
        version: text("version"),
        description: text("description"),
        profile_names: Vec::new(),
        trash_count: 0,
        error: None,
        usage_error: None,
    })
}

pub(crate) fn validate_package_deep(id: &str, root: &Path) -> Result<ExtensionEntry> {
    let manifest = read_manifest(root)?;
    let entry = entry_from_manifest(id, root, &manifest)?;
    tree_files(root)?;
    for ruleset in static_ruleset_paths(&manifest)? {
        let path = root.join(ruleset);
        let bytes =
            fs::read(&path).with_context(|| format!("Read static ruleset {}", path.display()))?;
        let json = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
        let rules: Value = serde_json::from_slice(json)
            .with_context(|| format!("Parse static ruleset {}", path.display()))?;
        ensure!(
            rules.is_array(),
            "Static ruleset must contain a JSON array: {}",
            path.display()
        );
    }
    Ok(entry)
}

fn import_lock() -> &'static std::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
}

/// Unpack a package into `stage`, pin its identity into the manifest, and
/// return the validated entry plus the directory that should become the
/// library entry.
fn stage_package(source: &Path, stage: &Path) -> Result<(ExtensionEntry, PathBuf)> {
    let header_key = unpack(source, stage)?;
    let root = manifest_root(stage)?;
    let mut manifest = read_manifest(&root)?;
    let declared = manifest_key(&manifest)?;
    if let (Some(header), Some(declared)) = (&header_key, &declared) {
        ensure!(
            header == declared,
            "CRX public key conflicts with manifest key"
        );
    }
    let key = header_key
        .or(declared)
        .map(Ok)
        .unwrap_or_else(new_public_key)?;
    let id = id_from_key(&key);
    manifest["key"] = Value::String(base64::engine::general_purpose::STANDARD.encode(key));
    fs::write(
        root.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest)?,
    )?;
    cleanup_generated_indexes(&root)?;
    let entry = validate_package_deep(&id, &root)?;
    Ok((entry, root))
}

fn prepare_stage() -> Result<PathBuf> {
    let lib = library_dir()?;
    let stage = lib.join(format!(".import-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&stage)?;
    Ok(stage)
}

pub fn import(source: &Path) -> Result<ExtensionEntry> {
    ensure!(
        source.try_exists()?,
        crate::errors::Failure::NotFound(format!(
            "Extension source does not exist: {}",
            source.display()
        ))
    );
    let _import = import_lock()
        .try_lock()
        .map_err(|_| crate::errors::conflict("Extension import is in progress"))?;
    let _activity = crate::operations::activity();
    {
        let _guard = crate::process::lock_profile_resources()?;
        profile::recover_interrupted_operations_locked()?;
        cleanup_staging_locked()?;
    }
    let stage = prepare_stage()?;
    let result = (|| {
        let (entry, root) = stage_package(source, &stage)?;
        let _guard = crate::process::lock_profile_resources()?;
        let destination = path_for(&entry.id)?;
        ensure!(
            !destination.exists(),
            crate::errors::conflict("Extension already exists in the library; remove its references before replacing it")
        );
        fs::rename(&root, &destination)?;
        Ok(entry)
    })();
    if stage.exists() {
        fs::remove_dir_all(&stage)?;
    }
    result
}

#[derive(Debug)]
pub(crate) enum UpsertOutcome {
    Installed(String),
    Unchanged(String),
    Replaced { from: String, to: String },
}

/// Install or update the extension identified by `expected_id` from an official
/// package. The extension ID travels in the manifest key, so a replacement
/// keeps every profile reference valid without rewriting profile files.
pub(crate) fn upsert(expected_id: &str, source: &Path) -> Result<UpsertOutcome> {
    upsert_with_options(expected_id, source, false)
}

pub(crate) fn upsert_with_options(
    expected_id: &str,
    source: &Path,
    allow_launching_profiles: bool,
) -> Result<UpsertOutcome> {
    ensure!(
        source.try_exists()?,
        crate::errors::Failure::NotFound(format!(
            "Extension source does not exist: {}",
            source.display()
        ))
    );
    validate_id(expected_id)?;
    let _import = import_lock()
        .try_lock()
        .map_err(|_| crate::errors::conflict("Extension import is in progress"))?;
    let _activity = crate::operations::activity();
    {
        let _guard = crate::process::lock_profile_resources()?;
        profile::recover_interrupted_operations_locked()?;
        cleanup_staging_locked()?;
    }
    let stage = prepare_stage()?;
    let result = (|| {
        let (entry, root) = stage_package(source, &stage)?;
        ensure!(
            entry.id == expected_id,
            "Downloaded extension identity does not match the requested extension"
        );
        let _guard = crate::process::lock_profile_resources()?;
        let destination = path_for(expected_id)?;
        if metadata_if_present(&destination)?.is_none() {
            rename(&root, &destination)?;
            return Ok(UpsertOutcome::Installed(entry.version));
        }
        // Re-check health and version under the lock so a concurrent backup
        // restore of a healthy same-version or newer build is never clobbered.
        let version = match validate_package_deep(expected_id, &destination) {
            Ok(current)
                if !crate::extension_sync::version_is_newer(&entry.version, &current.version) =>
            {
                return Ok(UpsertOutcome::Unchanged(current.version));
            }
            Ok(current) => current.version,
            Err(_) => read_manifest(&destination)
                .ok()
                .and_then(|manifest| manifest["version"].as_str().map(str::to_owned))
                .unwrap_or_else(|| "damaged".into()),
        };
        ensure_no_active_profile_uses(expected_id, allow_launching_profiles)?;
        let previous =
            library_dir()?.join(format!(".replace-{expected_id}-{}", uuid::Uuid::new_v4()));
        replace_path(&root, &destination, &previous)?;
        remove_best_effort(&previous);
        Ok(UpsertOutcome::Replaced {
            from: version,
            to: entry.version,
        })
    })();
    if stage.exists() {
        fs::remove_dir_all(&stage)?;
    }
    result
}

fn active_profile_using(id: &str, allow_launching_profiles: bool) -> Result<Option<String>> {
    for profile_id in crate::process::Tracker::shared().active_profile_ids() {
        if allow_launching_profiles
            && !crate::process::Tracker::shared().is_running_profile(&profile_id)
        {
            continue;
        }
        profile::validate_profile_id(&profile_id)?;
        let path = store::profiles_dir()?.join(format!("{profile_id}.json"));
        let bytes =
            fs::read(&path).with_context(|| format!("Read active profile {}", path.display()))?;
        let stored: profile::StoredProfile = serde_json::from_slice(&bytes)
            .with_context(|| format!("Parse active profile {}", path.display()))?;
        if stored.meta.extensions.iter().any(|selected| selected == id) {
            return Ok(Some(
                stored.config["name"]
                    .as_str()
                    .unwrap_or(&profile_id)
                    .to_owned(),
            ));
        }
    }
    Ok(None)
}

fn ensure_no_active_profile_uses(id: &str, allow_launching_profiles: bool) -> Result<()> {
    if let Some(name) = active_profile_using(id, allow_launching_profiles)? {
        bail!(crate::errors::conflict(format!(
            "Close the browser for \"{name}\" before updating this extension"
        )));
    }
    Ok(())
}

pub(crate) fn installed_version(id: &str) -> Result<Option<String>> {
    let _guard = crate::process::lock_profile_resources()?;
    recover_replacements_locked()?;
    let path = path_for(id)?;
    if metadata_if_present(&path)?.is_none() {
        return Ok(None);
    }
    Ok(Some(validate_package_deep(id, &path)?.version))
}

/// Add every ID to the default selection file, preserving entries the user
/// added and the existing order. Returns whether the file changed.
pub(crate) fn ensure_default_selection(ids: &[String]) -> Result<bool> {
    for id in ids {
        validate_id(id)?;
    }
    let path = store::config_root()?.join(DEFAULT_SELECTION_FILE);
    let mut selection: Vec<String> = match fs::read(&path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).with_context(|| format!("Read {}", path.display()))?
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error).with_context(|| format!("Read {}", path.display())),
    };
    let original = selection.clone();
    for id in ids {
        if !selection.iter().any(|selected| selected == id) {
            selection.push(id.clone());
        }
    }
    if selection == original && path.exists() {
        return Ok(false);
    }
    let mut bytes = serde_json::to_vec_pretty(&selection)?;
    bytes.push(b'\n');
    store::atomic_write(&path, &bytes)?;
    Ok(true)
}

#[derive(Debug, Default)]
pub(crate) struct Backfill {
    pub updated: usize,
    pub pending: Vec<String>,
}

/// Give existing profiles the default extension IDs once. `only` limits the
/// pass to profiles that a previous run could not edit because their browser
/// was running. Profiles already listing the IDs are never modified, so a
/// later manual selection is preserved.
pub(crate) fn backfill_profiles(ids: &[String], only: Option<&[String]>) -> Result<Backfill> {
    let mut outcome = Backfill::default();
    if ids.is_empty() {
        return Ok(outcome);
    }
    let _activity = crate::operations::activity();
    let _guard = crate::process::lock_profile_resources()?;
    profile::recover_interrupted_operations_locked()?;
    for entry in fs::read_dir(store::profiles_dir()?)? {
        let path = entry?.path();
        if path.extension().and_then(|value| value.to_str()) != Some("json") {
            continue;
        }
        let mut stored: profile::StoredProfile = match store::load_json_with_backup(&path) {
            Ok(stored) => stored,
            Err(error) => {
                eprintln!(
                    "[extensions] skipped unreadable profile {}: {error:#}",
                    path.display()
                );
                continue;
            }
        };
        if stored.meta.temporary {
            continue;
        }
        if let Some(only) = only {
            if !only.iter().any(|id| id == &stored.meta.id) {
                continue;
            }
        }
        let missing: Vec<String> = ids
            .iter()
            .filter(|id| !stored.meta.extensions.contains(id))
            .cloned()
            .collect();
        if missing.is_empty() {
            continue;
        }
        if profile::ensure_stopped(&stored.meta.id).is_err() {
            outcome.pending.push(stored.meta.id.clone());
            continue;
        }
        stored.meta.extensions.extend(missing);
        profile::save_raw(&mut stored)?;
        outcome.updated += 1;
    }
    Ok(outcome)
}

pub(crate) fn references(id: &str) -> Result<Vec<String>> {
    Ok(profile_references()?.remove(id).unwrap_or_default())
}

fn profile_references() -> Result<HashMap<String, Vec<String>>> {
    let mut references = HashMap::<String, Vec<String>>::new();
    for entry in fs::read_dir(store::profiles_dir()?)? {
        let path = entry?.path();
        if path.extension().and_then(|v| v.to_str()) != Some("json") {
            continue;
        }
        let stored: profile::StoredProfile = store::load_json_with_backup(&path)?;
        for id in &stored.meta.extensions {
            references.entry(id.clone()).or_default().push(
                stored
                    .config
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or(&stored.meta.id)
                    .to_string(),
            );
        }
    }
    Ok(references)
}

pub fn list() -> Result<Vec<ExtensionEntry>> {
    let _guard = crate::process::lock_profile_resources()?;
    profile::recover_interrupted_operations_locked()?;
    recover_replacements_locked()?;
    let (references, mut usage_error) = match profile_references() {
        Ok(references) => (references, None),
        Err(error) => (
            HashMap::new(),
            Some(format!("Unable to check profile references: {error:#}")),
        ),
    };
    let trash = match crate::trash::list_locked() {
        Ok(trash) => trash,
        Err(error) => {
            usage_error = Some(format!("Unable to check recycle-bin references: {error:#}"));
            Vec::new()
        }
    };
    let mut entries = Vec::new();
    for item in fs::read_dir(library_dir()?)? {
        let item = item?;
        let id = item.file_name().to_string_lossy().to_string();
        if id.starts_with('.') {
            continue;
        }
        let mut entry =
            validate_package_deep(&id, &item.path()).unwrap_or_else(|error| ExtensionEntry {
                id: id.clone(),
                name: id.clone(),
                version: String::new(),
                description: String::new(),
                profile_names: Vec::new(),
                trash_count: 0,
                error: Some(format!("{error:#}")),
                usage_error: None,
            });
        entry.profile_names = references.get(&id).cloned().unwrap_or_default();
        entry.usage_error = usage_error.clone();
        entry.trash_count = trash
            .iter()
            .filter(|item| item.extensions.contains(&id))
            .count();
        entries.push(entry);
    }
    entries.sort_by_key(|entry| entry.name.to_lowercase());
    Ok(entries)
}

pub fn delete(id: &str) -> Result<()> {
    let _activity = crate::operations::activity();
    let _guard = crate::process::lock_profile_resources()?;
    profile::recover_interrupted_operations_locked()?;
    recover_replacements_locked()?;
    ensure!(
        !default_selection()?.iter().any(|selected| selected == id),
        crate::errors::conflict(format!(
            "Remove this extension from {DEFAULT_SELECTION_FILE} before deleting it"
        ))
    );
    ensure!(
        references(id)?.is_empty()
            && !crate::trash::list_locked()?
                .iter()
                .any(|e| e.extensions.iter().any(|v| v == id)),
        crate::errors::conflict("Extension is referenced by a profile or the recycle bin; remove those references first")
    );
    let path = path_for(id)?;
    if metadata_if_present(&path)?.is_some() {
        let pending = library_dir()?.join(format!(".delete-{id}-{}", uuid::Uuid::new_v4()));
        rename(&path, &pending)?;
        crate::notify_store_changed("extensions");
        cleanup_deleted_extension_runtime(id);
        remove_path(&pending)
            .context("Extension removed from library; file cleanup remains pending")?;
    } else {
        cleanup_deleted_extension_runtime(id);
    }
    Ok(())
}

fn rename(from: &Path, to: &Path) -> Result<()> {
    fs::rename(from, to).with_context(|| format!("Rename {} to {}", from.display(), to.display()))
}

fn replace_path(source: &Path, target: &Path, previous: &Path) -> Result<()> {
    let had_target = metadata_if_present(target)?.is_some();
    if had_target {
        rename(target, previous)?;
    }
    if let Err(error) = rename(source, target) {
        if had_target {
            rename(previous, target).with_context(|| format!("Roll back after {error:#}"))?;
        }
        return Err(error);
    }
    Ok(())
}

fn remove_path(path: &Path) -> Result<()> {
    if let Some(metadata) = metadata_if_present(path)? {
        ensure!(
            !crate::profile_backup::is_link_or_reparse_point(&metadata),
            "Refusing to remove a linked extension path: {}",
            path.display()
        );
        if metadata.is_dir() {
            fs::remove_dir_all(path)
        } else {
            fs::remove_file(path)
        }
        .with_context(|| format!("Remove {}", path.display()))?;
    }
    Ok(())
}

fn remove_best_effort(path: &Path) {
    if let Err(error) = remove_path(path) {
        eprintln!("[extensions] cleanup remains pending: {error:#}");
    }
}

pub(crate) fn is_transient_io_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.downcast_ref::<std::io::Error>().is_some_and(|io| {
            matches!(
                io.kind(),
                std::io::ErrorKind::PermissionDenied
                    | std::io::ErrorKind::Interrupted
                    | std::io::ErrorKind::WouldBlock
            ) || matches!(io.raw_os_error(), Some(32 | 33))
        })
    })
}

fn recover_replacements_locked() -> Result<()> {
    let lib = library_dir()?;
    for entry in fs::read_dir(&lib).with_context(|| format!("Read {}", lib.display()))? {
        let entry = entry?;
        let name = entry.file_name();
        let Some((id, transaction)) = name
            .to_str()
            .and_then(|name| name.strip_prefix(".replace-"))
            .and_then(|name| name.split_once('-'))
        else {
            continue;
        };
        if validate_id(id).is_err() || uuid::Uuid::parse_str(transaction).is_err() {
            continue;
        }
        let backup = entry.path();
        check_directory(&backup)?;
        let target = lib.join(id);
        match validate_package_deep(id, &target) {
            Ok(_) => remove_best_effort(&backup),
            Err(error) if is_transient_io_error(&error) => {
                return Err(error).with_context(|| {
                    format!(
                        "Unable to verify extension {} during replacement recovery",
                        target.display()
                    )
                });
            }
            Err(_) => match validate_package_deep(id, &backup) {
                Ok(_) => {
                    let damaged = lib.join(format!(".delete-{id}-{}", uuid::Uuid::new_v4()));
                    replace_path(&backup, &target, &damaged)?;
                    remove_best_effort(&damaged);
                }
                Err(error) => eprintln!(
                    "[extensions] unusable replacement backup {}: {error:#}",
                    backup.display()
                ),
            },
        }
    }
    Ok(())
}

fn cleanup_staging_locked() -> Result<()> {
    recover_replacements_locked()?;
    for entry in fs::read_dir(library_dir()?)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        // `.replace-*` backups are only removed after the new version is in
        // place, so a failed restore never loses the last usable copy.
        if [".import-", ".restore-", ".delete-"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
        {
            remove_path(&entry.path())?;
        }
    }
    Ok(())
}

fn generated_index_directories(root: &Path) -> Result<Vec<PathBuf>> {
    check_directory(root)?;
    let mut paths = Vec::new();
    for metadata in fs::read_dir(root).with_context(|| format!("Read {}", root.display()))? {
        let metadata = metadata?;
        if metadata
            .file_name()
            .eq_ignore_ascii_case(GENERATED_INDEXED_RULESETS_REL[0])
        {
            let directory = metadata.path();
            check_directory(&directory)?;
            for generated in
                fs::read_dir(&directory).with_context(|| format!("Read {}", directory.display()))?
            {
                let generated = generated?;
                if generated
                    .file_name()
                    .eq_ignore_ascii_case(GENERATED_INDEXED_RULESETS_REL[1])
                {
                    paths.push(generated.path());
                }
            }
        }
    }
    Ok(paths)
}

fn cleanup_generated_indexes(root: &Path) -> Result<()> {
    for directory in generated_index_directories(root)? {
        check_directory(&directory)?;
        remove_path(&directory)?;
    }
    Ok(())
}

pub(crate) fn recover_and_cleanup_on_startup() -> Result<()> {
    let _import = import_lock()
        .lock()
        .map_err(|_| anyhow::anyhow!("Extension import lock poisoned"))?;
    let _guard = crate::process::lock_profile_resources()?;
    cleanup_staging_locked()?;
    for entry in fs::read_dir(library_dir()?)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(id) = name.to_str().filter(|id| validate_id(id).is_ok()) else {
            continue;
        };
        let cleanup = (|| -> Result<()> {
            for directory in generated_index_directories(&entry.path())? {
                if active_profile_using(id, false)?.is_some() {
                    break;
                }
                check_directory(&directory)?;
                remove_path(&directory)?;
            }
            Ok(())
        })();
        if let Err(error) = cleanup {
            eprintln!("[extensions] source index cleanup skipped for {id}: {error:#}");
        }
    }
    cleanup_orphan_profile_runtimes_locked();
    Ok(())
}

fn cleanup_orphan_profile_runtimes_locked() {
    let cleanup = (|| -> Result<()> {
        let runtime = library_dir()?.join(RUNTIME_DIR_NAME);
        if metadata_if_present(&runtime)?.is_none() {
            return Ok(());
        }
        check_directory(&runtime)?;
        let mut live_ids: HashSet<String> = crate::process::Tracker::shared()
            .active_profile_ids()
            .into_iter()
            .collect();
        for entry in fs::read_dir(store::profiles_dir()?)? {
            let path = entry?.path();
            if path.extension().and_then(|v| v.to_str()) == Some("json") {
                if let Some(stem) = path.file_stem().and_then(|v| v.to_str()) {
                    live_ids.insert(stem.to_owned());
                }
            }
        }
        for trashed in crate::trash::list_locked()? {
            live_ids.insert(trashed.profile_id);
        }
        for entry in
            fs::read_dir(&runtime).with_context(|| format!("Read {}", runtime.display()))?
        {
            let entry = entry?;
            let name = entry.file_name();
            let Some(profile_id) = name.to_str() else {
                continue;
            };
            if profile::validate_profile_id(profile_id).is_ok() && !live_ids.contains(profile_id) {
                remove_best_effort(&entry.path());
            }
        }
        Ok(())
    })();
    if let Err(error) = cleanup {
        eprintln!("[extensions] orphan runtime cleanup skipped: {error:#}");
    }
}

/// Call under the profile resource lock so validation sees a stable library.
pub fn load_paths(ids: &[String]) -> Result<Vec<PathBuf>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    recover_replacements_locked()?;
    let paths = selected_paths(&library_dir()?, ids)?;
    for (id, path) in ids.iter().zip(&paths) {
        validate_package_deep(id, path)
            .with_context(|| format!("Extension {id} is unavailable; restore it or deselect it"))?;
    }
    Ok(paths)
}

fn selected_paths(root: &Path, ids: &[String]) -> Result<Vec<PathBuf>> {
    let mut unique = HashSet::new();
    ids.iter()
        .map(|id| {
            validate_id(id)?;
            ensure!(unique.insert(id), "Duplicate extension selection");
            let path = root.join(id);
            ensure!(
                !path.to_string_lossy().contains(','),
                "Extension library path cannot contain a comma"
            );
            Ok(path)
        })
        .collect()
}

fn create_checked_directory(path: &Path) -> Result<()> {
    if metadata_if_present(path)?.is_none() {
        fs::create_dir(path).with_context(|| format!("Create {}", path.display()))?;
    }
    check_directory(path)
}

fn profile_runtime_root(profile_id: &str) -> Result<PathBuf> {
    profile::validate_profile_id(profile_id)?;
    let runtime = library_dir()?.join(RUNTIME_DIR_NAME);
    if metadata_if_present(&runtime)?.is_some() {
        check_directory(&runtime)?;
    }
    Ok(runtime.join(profile_id))
}

fn source_fingerprint(source: &Path, version: &str, files: &[PathBuf]) -> Result<String> {
    let mut digest = Sha256::new();
    digest.update(version.as_bytes());
    for relative in files {
        let file = source.join(relative);
        let metadata = non_link_metadata(&file)?;
        let modified = metadata
            .modified()
            .with_context(|| format!("Read modification time of {}", file.display()))?;
        let nanos = match modified.duration_since(UNIX_EPOCH) {
            Ok(duration) => duration.as_nanos() as i128,
            Err(error) => -(error.duration().as_nanos() as i128),
        };
        digest.update(serde_json::to_vec(&(relative, metadata.len(), nanos))?);
    }
    Ok(format!("{:x}", digest.finalize()))
}

fn runtime_matches_source(id: &str, target: &Path, source: &Path, files: &[PathBuf]) -> Result<()> {
    entry_from_manifest(id, target, &read_manifest(target)?)?;
    let target_files: HashSet<_> = tree_files(target)?.into_iter().collect();
    for relative in files {
        ensure!(
            target_files.contains(relative),
            "Runtime file is missing: {}",
            relative.display()
        );
        ensure!(
            non_link_metadata(&source.join(relative))?.len()
                == non_link_metadata(&target.join(relative))?.len(),
            "Runtime file size changed: {}",
            relative.display()
        );
    }
    Ok(())
}

fn read_secure_preferences(user_data_dir: &Path) -> Option<Value> {
    let (path, _) = resource_file(user_data_dir, "Default/Secure Preferences").ok()?;
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn preferred_ruleset_numbers(preferences: &Value, id: &str, count: usize) -> Vec<usize> {
    let extension = &preferences["extensions"]["settings"][id];
    let mut numbers: Vec<_> = extension["dnr_enabled_ruleset_ids"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|number| usize::try_from(number.as_u64()?).ok())
        .chain(
            extension["dnr_static_ruleset"]
                .as_object()
                .into_iter()
                .flat_map(|dict| dict.keys())
                .filter_map(|key| key.parse().ok()),
        )
        .filter(|number| (1..=count).contains(number))
        .collect();
    numbers.sort_unstable();
    numbers.dedup();
    numbers
}

fn index_is_usable(path: &Path) -> Result<bool> {
    let Some(metadata) = metadata_if_present(path)? else {
        return Ok(false);
    };
    ensure!(
        !crate::profile_backup::is_link_or_reparse_point(&metadata) && metadata.is_file(),
        "Invalid DNR index file: {}",
        path.display()
    );
    let mut header = [0; DNR_SENTINEL_BYTES.len()];
    if metadata.len() < header.len() as u64 {
        return Ok(false);
    }
    fs::File::open(path)
        .and_then(|mut file| file.read_exact(&mut header))
        .with_context(|| format!("Read DNR index {}", path.display()))?;
    Ok(if metadata.len() == header.len() as u64 {
        header == DNR_SENTINEL_BYTES
    } else {
        metadata.len() >= 32
            && header.starts_with(DNR_HEADER_PREFIX)
            && matches!(header[DNR_HEADER_PREFIX.len()], b'1'..=b'9')
    })
}

fn ensure_ruleset_indexes(
    root: &Path,
    numbers: impl IntoIterator<Item = usize>,
    repairing: bool,
) -> Result<()> {
    let mut numbers = numbers.into_iter().peekable();
    if numbers.peek().is_none() {
        return Ok(());
    }
    let [metadata, generated] = GENERATED_INDEXED_RULESETS_REL;
    let metadata = root.join(metadata);
    let generated = metadata.join(generated);
    create_checked_directory(&metadata)?;
    create_checked_directory(&generated)?;
    for number in numbers {
        let path = generated.join(format!("_ruleset{number}"));
        if !repairing {
            write_runtime_bytes(&path, DNR_SENTINEL_BYTES)
                .with_context(|| format!("Write DNR index sentinel {}", path.display()))?;
        } else if !index_is_usable(&path)? {
            publish_runtime_bytes(&path, DNR_SENTINEL_BYTES)
                .with_context(|| format!("Write DNR index sentinel {}", path.display()))?;
            eprintln!(
                "[extensions] repaired missing/corrupted DNR ruleset index {}",
                path.display()
            );
        }
    }
    Ok(())
}

fn write_runtime_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("Runtime file has no parent")?;
    let absolute = fs::canonicalize(parent)
        .with_context(|| format!("Resolve runtime directory {}", parent.display()))?;
    fs::write(
        absolute.join(path.file_name().context("Runtime file has no name")?),
        bytes,
    )?;
    Ok(())
}

fn publish_runtime_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    // The Windows publisher also creates a temporary sibling, which can take
    // these nested paths past MAX_PATH. Pass it an extended-length path.
    let parent = path.parent().context("Runtime file has no parent")?;
    let absolute = fs::canonicalize(parent)
        .with_context(|| format!("Resolve runtime directory {}", parent.display()))?;
    store::publish_bytes(
        &absolute.join(path.file_name().context("Runtime file has no name")?),
        bytes,
    )
}

pub(crate) fn prepare_profile_load_paths(
    profile_id: &str,
    ids: &[String],
    user_data_dir: &Path,
) -> Result<Vec<PathBuf>> {
    let (runtime_root, sources, targets) = {
        let _guard = crate::process::lock_profile_resources()?;
        let runtime_root = profile_runtime_root(profile_id)?;
        if ids.is_empty() {
            remove_path(&runtime_root)?;
            return Ok(Vec::new());
        }
        recover_replacements_locked()?;
        let sources = selected_paths(&library_dir()?, ids)?;
        let targets = selected_paths(&runtime_root, ids)?;
        create_checked_directory(runtime_root.parent().unwrap())?;
        create_checked_directory(&runtime_root)?;
        (runtime_root, sources, targets)
    };

    let mut preferences = None;
    for (id, (source, target)) in ids.iter().zip(sources.iter().zip(&targets)) {
        let state = runtime_root.join(format!(".state-{id}.json"));
        let mut rebuilt = false;
        for attempt in 0..2 {
            // Snapshot source metadata under the lock, then release it before
            // doing heavy JSON validation and directory materialization.
            let plan = {
                let _guard = crate::process::lock_profile_resources()?;
                let manifest = read_manifest(source)?;
                let entry = entry_from_manifest(id, source, &manifest)?;
                let rulesets = static_ruleset_paths(&manifest)?.len();
                let files = tree_files(source)?;
                let fingerprint = source_fingerprint(source, &entry.version, &files)?;
                let saved = non_link_metadata(&state)
                    .ok()
                    .filter(fs::Metadata::is_file)
                    .and_then(|_| fs::read(&state).ok())
                    .and_then(|bytes| serde_json::from_slice::<String>(&bytes).ok());
                if saved.as_ref() == Some(&fingerprint)
                    && runtime_matches_source(id, target, source, &files).is_ok()
                {
                    if rulesets > 0 {
                        let preferences = preferences.get_or_insert_with(|| {
                            read_secure_preferences(user_data_dir).unwrap_or(Value::Null)
                        });
                        let preferred = preferred_ruleset_numbers(preferences, id, rulesets);
                        let numbers = preferred.iter().copied().chain(
                            (1..=rulesets)
                                .filter(|number| preferred.binary_search(number).is_err()),
                        );
                        ensure_ruleset_indexes(target, numbers, true)?;
                    }
                    None
                } else {
                    Some((rulesets, files, fingerprint))
                }
            };
            let Some((rulesets, files, fingerprint)) = plan else {
                rebuilt = true;
                break;
            };

            let transaction = &uuid::Uuid::new_v4().simple().to_string()[..8];
            let stage = runtime_root.join(format!(".s-{transaction}"));
            let old = runtime_root.join(format!(".o-{transaction}"));
            let staged = (|| -> Result<()> {
                validate_package_deep(id, source)?;
                materialize_tree(source, &stage, &files, true)?;
                ensure_ruleset_indexes(&stage, 1..=rulesets, false)?;
                Ok(())
            })();
            if let Err(error) = staged {
                remove_best_effort(&stage);
                if attempt == 0 {
                    let changed = (|| -> Result<bool> {
                        let _guard = crate::process::lock_profile_resources()?;
                        let current_manifest = read_manifest(source)?;
                        let current_entry = entry_from_manifest(id, source, &current_manifest)?;
                        let current_files = tree_files(source)?;
                        let current_fingerprint =
                            source_fingerprint(source, &current_entry.version, &current_files)?;
                        Ok(current_fingerprint != fingerprint)
                    })();
                    if matches!(changed, Ok(true)) {
                        continue;
                    }
                }
                return Err(error);
            }

            let commit = (|| -> Result<bool> {
                let _guard = crate::process::lock_profile_resources()?;
                let current_manifest = read_manifest(source)?;
                let current_entry = entry_from_manifest(id, source, &current_manifest)?;
                let current_files = tree_files(source)?;
                let current_fingerprint =
                    source_fingerprint(source, &current_entry.version, &current_files)?;
                if current_fingerprint != fingerprint {
                    Ok(false)
                } else {
                    replace_path(&stage, target, &old)?;
                    remove_best_effort(&old);
                    publish_runtime_bytes(&state, &serde_json::to_vec(&fingerprint)?)
                        .with_context(|| format!("Write runtime state {}", state.display()))?;
                    Ok(true)
                }
            })();
            remove_best_effort(&stage);
            match commit? {
                true => {
                    rebuilt = true;
                    break;
                }
                false if attempt == 0 => continue,
                false => bail!("Extension {id} changed while preparing profile runtime view"),
            }
        }
        ensure!(rebuilt, "Failed to prepare runtime view for extension {id}");
    }
    let _guard = crate::process::lock_profile_resources()?;
    for entry in
        fs::read_dir(&runtime_root).with_context(|| format!("Read {}", runtime_root.display()))?
    {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let id = name
            .strip_prefix(".state-")
            .and_then(|name| name.strip_suffix(".json"))
            .unwrap_or(name);
        if (validate_id(id).is_ok() && !ids.iter().any(|selected| selected == id))
            || [".s-", ".o-"].iter().any(|prefix| name.starts_with(prefix))
            || (name.starts_with("..state-") && name.ends_with(".tmp"))
        {
            remove_best_effort(&entry.path());
        }
    }
    Ok(targets)
}

/// Call under the profile resource lock after the profile is permanently removed.
pub(crate) fn remove_profile_runtime(profile_id: &str) {
    if let Err(error) = profile_runtime_root(profile_id).and_then(|root| remove_path(&root)) {
        eprintln!("[extensions] runtime cleanup failed for {profile_id}: {error:#}");
    }
}

fn cleanup_deleted_extension_runtime(id: &str) {
    let cleanup = (|| -> Result<()> {
        let runtime = library_dir()?.join(RUNTIME_DIR_NAME);
        if metadata_if_present(&runtime)?.is_none() {
            return Ok(());
        }
        check_directory(&runtime)?;
        for entry in
            fs::read_dir(&runtime).with_context(|| format!("Read {}", runtime.display()))?
        {
            let entry = entry?;
            if entry
                .file_name()
                .to_str()
                .is_some_and(|name| profile::validate_profile_id(name).is_ok())
            {
                let root = entry.path();
                if let Err(error) = check_directory(&root) {
                    eprintln!("[extensions] runtime cleanup skipped: {error:#}");
                    continue;
                }
                remove_best_effort(&root.join(id));
                remove_best_effort(&root.join(format!(".state-{id}.json")));
            }
        }
        Ok(())
    })();
    if let Err(error) = cleanup {
        eprintln!("[extensions] runtime cleanup failed for {id}: {error:#}");
    }
}

/// A restore either reuses identical files or installs the captured version.
/// A different version under the same ID is a conflict, never an overwrite.
pub(crate) fn restore_files(id: &str, source: &Path) -> Result<bool> {
    validate_package_deep(id, source)?;
    recover_replacements_locked()?;
    let target = path_for(id)?;
    let files = tree_files(source)?;
    if target.exists() {
        validate_package_deep(id, &target)?;
        ensure!(
            files == tree_files(&target)?,
            "Extension restore conflicts with installed files: {id}"
        );
        for file in files {
            ensure!(
                fs::read(source.join(&file))? == fs::read(target.join(file))?,
                "Extension restore conflicts with installed version: {id}"
            );
        }
        return Ok(false);
    }
    let stage = library_dir()?.join(format!(".restore-{}", uuid::Uuid::new_v4()));
    let result = (|| {
        copy_tree(source, &stage)?;
        fs::rename(&stage, &target)?;
        Ok(true)
    })();
    if stage.exists() {
        fs::remove_dir_all(stage)?;
    }
    result
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn fixture(directory: &Path) -> ExtensionEntry {
        fs::create_dir_all(directory).unwrap();
        fs::write(directory.join("manifest.json"), r#"{"manifest_version":3,"name":"StorageFixture","version":"1.0","permissions":["storage"],"background":{"service_worker":"worker.js"}}"#).unwrap();
        fs::write(directory.join("worker.js"), "chrome.runtime.onInstalled.addListener(() => chrome.storage.local.set({installed: true}));").unwrap();
        fs::write(
            directory.join("check.html"),
            "<!doctype html><title>Extension fixture</title><p>Extension fixture</p>",
        )
        .unwrap();
        import(directory).unwrap()
    }

    fn dnr_fixture(directory: &Path) -> ExtensionEntry {
        fs::create_dir_all(directory.join("_metadata")).unwrap();
        fs::write(
            directory.join("_metadata/verified_contents.json"),
            "verified",
        )
        .unwrap();
        fs::write(
            directory.join("manifest.json"),
            serde_json::json!({
                "manifest_version": 3,
                "name": "DNR fixture",
                "version": "1.0",
                "background": {"service_worker": "worker.js"},
                "content_scripts": [{"js": ["script.js"], "css": ["style.css"]}],
                "declarative_net_request": {"rule_resources": [
                    {"id": "first", "path": "rules-one.json"},
                    {"id": "second", "path": "rules-two.json"},
                    {"id": "third", "path": "rules-three.json"}
                ]}
            })
            .to_string(),
        )
        .unwrap();
        for file in ["worker.js", "script.js", "style.css"] {
            fs::write(directory.join(file), "/* fixture */").unwrap();
        }
        for file in ["rules-one.json", "rules-two.json", "rules-three.json"] {
            fs::write(directory.join(file), b"\xef\xbb\xbf[]").unwrap();
        }
        import(directory).unwrap()
    }

    fn generated(root: &Path) -> PathBuf {
        GENERATED_INDEXED_RULESETS_REL
            .iter()
            .fold(root.to_path_buf(), |path, name| path.join(name))
    }

    #[test]
    fn deep_validation_checks_declared_files_and_static_json() {
        let test = store::TestStore::new();
        let entry = dnr_fixture(&test.root.join("source"));
        let installed = path_for(&entry.id).unwrap();
        assert!(validate_package_deep(&entry.id, &installed).is_ok());
        for missing in ["worker.js", "script.js", "style.css", "rules-one.json"] {
            let path = installed.join(missing);
            let bytes = fs::read(&path).unwrap();
            fs::remove_file(&path).unwrap();
            assert!(format!(
                "{:#}",
                validate_package_deep(&entry.id, &installed).unwrap_err()
            )
            .contains(missing));
            fs::write(path, bytes).unwrap();
        }
        let rules = installed.join("rules-one.json");
        for invalid in [b"[".as_slice(), b"{}", b""] {
            fs::write(&rules, invalid).unwrap();
            assert!(validate_package_deep(&entry.id, &installed).is_err());
            assert!(read_entry(&entry.id, &installed).is_err());
        }
        let mut manifest = read_manifest(&installed).unwrap();
        for unsafe_path in [
            "../worker.js",
            "folder/../worker.js",
            r"..\worker.js",
            "/worker.js",
            "C:worker.js",
            "worker.js:stream",
        ] {
            manifest["background"]["service_worker"] = Value::String(unsafe_path.into());
            fs::write(
                installed.join("manifest.json"),
                serde_json::to_vec(&manifest).unwrap(),
            )
            .unwrap();
            assert!(
                format!("{:#}", read_entry(&entry.id, &installed).unwrap_err())
                    .contains("Invalid extension resource path")
            );
        }
    }

    #[test]
    fn backup_restore_and_startup_exclude_generated_source_indexes() {
        let test = store::TestStore::new();
        let entry = dnr_fixture(&test.root.join("source"));
        let installed = path_for(&entry.id).unwrap();
        let captured = test.root.join("captured");
        copy_tree(&installed, &captured).unwrap();
        let cached = captured.join("_METADATA/GENERATED_INDEXED_RULESETS");
        fs::create_dir_all(&cached).unwrap();
        fs::write(cached.join("_ruleset1"), b"backup cache").unwrap();
        let source_indexes = generated(&installed);
        fs::create_dir_all(&source_indexes).unwrap();
        fs::write(source_indexes.join("_ruleset1"), b"local cache").unwrap();
        assert!(tree_files(&captured)
            .unwrap()
            .contains(&PathBuf::from("_metadata").join("verified_contents.json")));
        assert!(!tree_files(&captured)
            .unwrap()
            .iter()
            .any(|file| file.ends_with("_ruleset1")));
        assert!(!restore_files(&entry.id, &captured).unwrap());

        let profile_id = profile_selecting(&entry.id);
        let reservation = crate::process::Tracker::shared()
            .reserve_launch(&profile_id)
            .unwrap();
        recover_and_cleanup_on_startup().unwrap();
        assert!(source_indexes.is_dir());
        drop(reservation);
        recover_and_cleanup_on_startup().unwrap();
        assert!(!source_indexes.exists());
        assert!(installed.join("_metadata/verified_contents.json").is_file());

        let mut stored = profile::load_raw(&profile_id).unwrap();
        stored.meta.extensions.clear();
        profile::save_raw(&mut stored).unwrap();
        delete(&entry.id).unwrap();
        assert!(restore_files(&entry.id, &captured).unwrap());
        assert!(!generated(&installed).exists());
    }

    #[test]
    fn interrupted_replacement_recovers_missing_or_damaged_targets() {
        let test = store::TestStore::new();
        let entry = dnr_fixture(&test.root.join("source"));
        let target = path_for(&entry.id).unwrap();
        let ids = [entry.id.clone()];
        for target_condition in ["missing", "damaged", "healthy"] {
            let backup =
                target.with_file_name(format!(".replace-{}-{}", entry.id, uuid::Uuid::new_v4()));
            copy_tree(&target, &backup).unwrap();
            match target_condition {
                "missing" => fs::remove_dir_all(&target).unwrap(),
                "damaged" => fs::write(target.join("rules-one.json"), b"invalid").unwrap(),
                _ => fs::write(target.join("new-version-only.txt"), b"keep me").unwrap(),
            }
            assert_eq!(load_paths(&ids).unwrap(), std::slice::from_ref(&target));
            assert!(validate_package_deep(&entry.id, &target).is_ok());
            assert!(!backup.exists());
            assert_eq!(
                target.join("new-version-only.txt").exists(),
                target_condition == "healthy"
            );
        }
    }

    #[test]
    fn runtime_views_isolate_indexes_repair_the_cache_and_follow_source_updates() {
        let test = store::TestStore::new();
        let entry = dnr_fixture(&test.root.join("source"));
        let source = path_for(&entry.id).unwrap();
        let ids = [entry.id.clone()];
        let user_data = test.root.join("first-user-data");
        let preferences = user_data.join("Default/Secure Preferences");
        fs::create_dir_all(preferences.parent().unwrap()).unwrap();
        let prefs_bytes = serde_json::to_vec(&serde_json::json!({"extensions": {"settings": {
            (&entry.id): {"dnr_enabled_ruleset_ids": [2, 30], "dnr_static_ruleset": {"3": {"checksum": 42}}}
        }}})).unwrap();
        fs::write(&preferences, &prefs_bytes).unwrap();
        let load_first = || {
            prepare_profile_load_paths("first", &ids, &user_data)
                .unwrap()
                .pop()
                .unwrap()
        };
        let first = load_first();
        assert_eq!(
            first,
            library_dir()
                .unwrap()
                .join(".runtime")
                .join("first")
                .join(&entry.id)
        );
        let second =
            prepare_profile_load_paths("second", &ids, &test.root.join("second-user-data"))
                .unwrap()
                .pop()
                .unwrap();
        let first_indexes = generated(&first);
        let second_indexes = generated(&second);
        for index in 1..=3 {
            for directory in [&first_indexes, &second_indexes] {
                assert_eq!(
                    fs::read(directory.join(format!("_ruleset{index}"))).unwrap(),
                    DNR_SENTINEL_BYTES
                );
            }
        }
        fs::write(first.join("_metadata/verified_contents.json"), "runtime!").unwrap();
        assert_eq!(
            fs::read(source.join("_metadata/verified_contents.json")).unwrap(),
            b"verified"
        );
        let healthy_index = b"---------Version=37\nvalid cached DNR data";
        fs::write(first_indexes.join("_ruleset1"), healthy_index).unwrap();
        fs::remove_file(first_indexes.join("_ruleset2")).unwrap();
        fs::write(first_indexes.join("_ruleset3"), b"---------Version=37").unwrap();
        fs::write(first_indexes.join("_ruleset30"), healthy_index).unwrap();
        assert_eq!(load_first(), first);
        assert_eq!(
            fs::read(first_indexes.join("_ruleset1")).unwrap(),
            healthy_index
        );
        assert_eq!(
            fs::read(first_indexes.join("_ruleset2")).unwrap(),
            DNR_SENTINEL_BYTES
        );
        assert_eq!(
            fs::read(first_indexes.join("_ruleset3")).unwrap(),
            DNR_SENTINEL_BYTES
        );
        assert_eq!(
            fs::read(first_indexes.join("_ruleset30")).unwrap(),
            healthy_index
        );
        assert_eq!(
            fs::read(second_indexes.join("_ruleset1")).unwrap(),
            DNR_SENTINEL_BYTES
        );
        assert_eq!(fs::read(&preferences).unwrap(), prefs_bytes);
        assert!(!generated(&source).exists());
        fs::write(
            first_indexes.join("_ruleset2"),
            b"corrupt index header with plenty of data",
        )
        .unwrap();
        load_first();
        assert_eq!(
            fs::read(first_indexes.join("_ruleset2")).unwrap(),
            DNR_SENTINEL_BYTES
        );

        let update = test.root.join("update");
        copy_tree(&source, &update).unwrap();
        let mut manifest = read_manifest(&update).unwrap();
        manifest["version"] = Value::String("2.0".into());
        fs::write(
            update.join("manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        upsert(&entry.id, &update).unwrap();
        assert_eq!(read_entry(&entry.id, &second).unwrap().version, "1.0");
        load_first();
        assert_eq!(read_entry(&entry.id, &first).unwrap().version, "2.0");
        assert!(!first_indexes.join("_ruleset30").exists());
        for index in 1..=3 {
            assert_eq!(
                fs::read(first_indexes.join(format!("_ruleset{index}"))).unwrap(),
                DNR_SENTINEL_BYTES
            );
        }

        let other = fixture(&test.root.join("other"));
        let both = [other.id.clone(), entry.id.clone()];
        assert_eq!(
            prepare_profile_load_paths("first", &both, &user_data).unwrap(),
            [first.with_file_name(&other.id), first.clone()]
        );
        prepare_profile_load_paths("first", &[other.id], &user_data).unwrap();
        assert!(!first.exists());
        assert!(!first
            .with_file_name(format!(".state-{}.json", entry.id))
            .exists());
        assert!(prepare_profile_load_paths("first", &[], &user_data)
            .unwrap()
            .is_empty());
        assert!(!first.parent().unwrap().exists());
        remove_profile_runtime("second");
        assert!(!second.parent().unwrap().exists());
        assert!(library_dir().unwrap().join(RUNTIME_DIR_NAME).is_dir());
    }

    fn profile_selecting(id: &str) -> String {
        crate::save_profile_core(
            None,
            serde_json::json!({
                "name": "Extension test profile",
                "noise": {
                    "canvas": {"enabled": true, "seed": 0},
                    "webgl": {"enabled": true, "seed": 0, "intensity": 0.0005}
                },
                "_meta": {"id": "", "extensions": [id]}
            }),
            false,
        )
        .unwrap()
        .id
    }

    #[test]
    fn broken_same_version_repair_allows_concurrent_launch_reservations_and_keeps_healthy_builds() {
        let test = store::TestStore::new();
        let entry = dnr_fixture(&test.root.join("source"));
        let installed = path_for(&entry.id).unwrap();
        let package = test.root.join("good-package");
        copy_tree(&installed, &package).unwrap();
        let first_profile = profile_selecting(&entry.id);
        let second_profile = profile_selecting(&entry.id);
        let tracker = crate::process::Tracker::shared();
        let first_reservation = tracker.reserve_launch(&first_profile).unwrap();
        let second_reservation = tracker.reserve_launch(&second_profile).unwrap();
        fs::write(installed.join("rules-one.json"), b"broken").unwrap();
        assert!(upsert(&entry.id, &package).is_err());
        assert!(
            matches!(upsert_with_options(&entry.id, &package, true).unwrap(),
            UpsertOutcome::Replaced { from, to } if from == "1.0" && to == "1.0")
        );
        assert!(validate_package_deep(&entry.id, &installed).is_ok());
        // Once healthy, even a repair call must not clobber same-version or newer builds.
        assert!(matches!(
            upsert_with_options(&entry.id, &package, true).unwrap(),
            UpsertOutcome::Unchanged(version) if version == "1.0"
        ));
        drop(first_reservation);
        drop(second_reservation);

        // Orphan runtime directories for non-existent profiles are pruned on startup recovery.
        let orphan_dir = library_dir()
            .unwrap()
            .join(RUNTIME_DIR_NAME)
            .join("orphan-profile");
        let live_dir = library_dir()
            .unwrap()
            .join(RUNTIME_DIR_NAME)
            .join(&first_profile);
        fs::create_dir_all(&orphan_dir).unwrap();
        fs::create_dir_all(&live_dir).unwrap();
        recover_and_cleanup_on_startup().unwrap();
        assert!(!orphan_dir.exists());
        assert!(live_dir.is_dir());
    }

    fn zip_bytes(root: &Path) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for file in tree_files(root).unwrap() {
            zip.start_file(
                file.to_string_lossy().replace('\\', "/"),
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
            zip.write_all(&fs::read(root.join(file)).unwrap()).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    fn field(tag: u64, value: &[u8]) -> Vec<u8> {
        fn put(mut n: u64, out: &mut Vec<u8>) {
            while n >= 128 {
                out.push(n as u8 | 128);
                n >>= 7;
            }
            out.push(n as u8);
        }
        let mut out = Vec::new();
        put(tag << 3 | 2, &mut out);
        put(value.len() as u64, &mut out);
        out.extend_from_slice(value);
        out
    }

    #[test]
    fn damaged_extension_does_not_hide_healthy_entries_and_mv2_is_rejected() {
        let test = store::TestStore::new();
        let healthy = fixture(&test.root.join("healthy"));
        let damaged = fixture(&test.root.join("damaged"));
        fs::write(path_for(&damaged.id).unwrap().join("manifest.json"), b"{").unwrap();
        let entries = list().unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries
            .iter()
            .find(|e| e.id == healthy.id)
            .unwrap()
            .error
            .is_none());
        assert!(entries
            .iter()
            .find(|e| e.id == damaged.id)
            .unwrap()
            .error
            .is_some());
        let source = test.root.join("mv2");
        fs::create_dir(&source).unwrap();
        fs::write(
            source.join("manifest.json"),
            br#"{"manifest_version":2,"name":"Legacy","version":"1.0"}"#,
        )
        .unwrap();
        assert!(import(&source)
            .unwrap_err()
            .to_string()
            .contains("Manifest V3"));
    }

    #[test]
    fn upsert_replaces_only_the_same_identity_and_keeps_references_valid() {
        let test = store::TestStore::new();
        let entry = fixture(&test.root.join("v1"));
        let installed = path_for(&entry.id).unwrap();
        let key = read_manifest(&installed).unwrap()["key"]
            .as_str()
            .unwrap()
            .to_string();

        let source = test.root.join("v2");
        fs::create_dir(&source).unwrap();
        fs::write(
            source.join("manifest.json"),
            serde_json::json!({
                "manifest_version": 3,
                "name": "StorageFixture",
                "version": "2.0",
                "key": key,
                "permissions": ["storage"],
                "background": {"service_worker": "worker.js"}
            })
            .to_string(),
        )
        .unwrap();
        fs::write(source.join("worker.js"), "// v2").unwrap();
        let package = test.root.join("v2.zip");
        fs::write(&package, zip_bytes(&source)).unwrap();

        match upsert(&entry.id, &package).unwrap() {
            UpsertOutcome::Replaced { from, to } => {
                assert_eq!(from, "1.0");
                assert_eq!(to, "2.0");
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
        assert_eq!(
            installed_version(&entry.id).unwrap().as_deref(),
            Some("2.0")
        );
        assert_eq!(read_manifest(&installed).unwrap()["key"], key);
        assert!(matches!(
            upsert(&entry.id, &package).unwrap(),
            UpsertOutcome::Unchanged(version) if version == "2.0"
        ));

        let foreign = test.root.join("foreign");
        fs::create_dir(&foreign).unwrap();
        fs::write(
            foreign.join("manifest.json"),
            serde_json::json!({
                "manifest_version": 3,
                "name": "Foreign",
                "version": "3.0"
            })
            .to_string(),
        )
        .unwrap();
        let foreign_package = test.root.join("foreign.zip");
        fs::write(&foreign_package, zip_bytes(&foreign)).unwrap();
        assert!(upsert(&entry.id, &foreign_package).is_err());
        assert_eq!(
            installed_version(&entry.id).unwrap().as_deref(),
            Some("2.0")
        );
    }

    #[test]
    fn default_selection_merges_without_reordering_or_duplicating() {
        let _test = store::TestStore::new();
        let first = "a".repeat(32);
        let second = "b".repeat(32);
        assert!(ensure_default_selection(std::slice::from_ref(&first)).unwrap());
        assert!(!ensure_default_selection(std::slice::from_ref(&first)).unwrap());
        assert!(ensure_default_selection(std::slice::from_ref(&second)).unwrap());
        assert_eq!(default_selection().unwrap(), vec![first, second]);
        assert!(ensure_default_selection(&["invalid".into()]).is_err());
    }

    #[test]
    fn backfill_adds_defaults_once_and_respects_later_selections() {
        let _test = store::TestStore::new();
        let create = |name: &str| {
            crate::save_profile_core(
                None,
                serde_json::json!({
                    "name": name,
                    "noise": {
                        "canvas": {"enabled": true, "seed": 0},
                        "webgl": {"enabled": true, "seed": 0, "intensity": 0.0005}
                    },
                    "_meta": {"id": "", "extensions": []}
                }),
                false,
            )
            .unwrap()
        };
        let first = create("Legacy one");
        let second = create("Legacy two");
        let first_id = "a".repeat(32);
        let second_id = "b".repeat(32);

        let outcome = backfill_profiles(std::slice::from_ref(&first_id), None).unwrap();
        assert_eq!(outcome.updated, 2);
        assert!(outcome.pending.is_empty());
        for id in [&first.id, &second.id] {
            assert_eq!(
                profile::load_raw(id).unwrap().meta.extensions,
                vec![first_id.clone()]
            );
        }

        // A deliberate removal stays removed on the next pass.
        let mut stored = profile::load_raw(&first.id).unwrap();
        stored.meta.extensions.clear();
        profile::save_raw(&mut stored).unwrap();
        // The sync passes only the pending list after the first workspace pass.
        assert_eq!(
            backfill_profiles(std::slice::from_ref(&first_id), Some(&[]))
                .unwrap()
                .updated,
            0
        );
        assert!(profile::load_raw(&first.id)
            .unwrap()
            .meta
            .extensions
            .is_empty());

        // A pending pass only touches the listed profile.
        let mut second_stored = profile::load_raw(&second.id).unwrap();
        second_stored.meta.extensions.clear();
        profile::save_raw(&mut second_stored).unwrap();
        let pending = [second.id.clone()];
        assert_eq!(
            backfill_profiles(std::slice::from_ref(&second_id), Some(&pending))
                .unwrap()
                .updated,
            1
        );
        assert_eq!(
            profile::load_raw(&second.id).unwrap().meta.extensions,
            [second_id]
        );
    }

    #[test]
    fn directory_zip_and_crx_preserve_identity_and_reject_conflicts() {
        let test = store::TestStore::new();
        let source = test.root.join("source");
        let entry = fixture(&source);
        let original = read_manifest(&source).unwrap();
        assert!(original.get("key").is_none(), "user source is immutable");
        let installed = path_for(&entry.id).unwrap();
        let manifest = read_manifest(&installed).unwrap();
        let key = manifest_key(&manifest).unwrap().unwrap();
        let zip = zip_bytes(&installed);
        let packaged = test.root.join("extension.zip");
        fs::write(&packaged, &zip).unwrap();
        assert!(import(&packaged)
            .unwrap_err()
            .to_string()
            .contains("already exists"));
        let moved = test.root.join("moved");
        copy_tree(&installed, &moved).unwrap();
        assert_eq!(read_entry(&entry.id, &moved).unwrap().id, entry.id);
        let proof = field(1, &key);
        let mut header = field(2, &proof);
        header.extend(field(10000, &field(1, &Sha256::digest(&key)[..16])));
        let mut crx = b"Cr24".to_vec();
        crx.extend(3u32.to_le_bytes());
        crx.extend((header.len() as u32).to_le_bytes());
        crx.extend(header);
        crx.extend(&zip);
        let (payload, parsed_key) = archive_payload(&crx).unwrap();
        assert_eq!(payload, zip);
        assert_eq!(parsed_key.unwrap(), key);
        delete(&entry.id).unwrap();
        fs::write(&packaged, &crx).unwrap();
        assert_eq!(import(&packaged).unwrap().id, entry.id);
        assert_eq!(
            read_manifest(&path_for(&entry.id).unwrap()).unwrap(),
            manifest
        );
        assert!(archive_payload(&crx[..11]).is_err());
        let restore_source = test.root.join("conflict");
        copy_tree(&installed, &restore_source).unwrap();
        fs::write(restore_source.join("worker.js"), "different version").unwrap();
        assert!(restore_files(&entry.id, &restore_source).is_err());
        assert_ne!(
            fs::read(installed.join("worker.js")).unwrap(),
            b"different version"
        );
    }

    #[test]
    fn extension_archive_cannot_escape_import_stage() {
        let test = store::TestStore::new();
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        zip.start_file("../escaped.txt", zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"escaped").unwrap();
        let path = test.root.join("unsafe.zip");
        fs::write(&path, zip.finish().unwrap().into_inner()).unwrap();
        assert!(import(&path).is_err());
        assert!(!store::extensions_dir()
            .unwrap()
            .join("escaped.txt")
            .exists());
        assert_eq!(
            fs::read_dir(store::extensions_dir().unwrap())
                .unwrap()
                .count(),
            0
        );
    }

    #[tokio::test]
    #[ignore = "requires SHARDX_TEST_BROWSER pointing to the actual Chromium executable"]
    async fn real_chromium_isolated_dnr_extension_upgrade_and_self_heal() {
        use futures_util::{SinkExt, StreamExt};
        use serde_json::json;
        use std::time::Duration;

        async fn eval_ws(ws_url: &str, expression: &str) -> Value {
            tokio::time::timeout(Duration::from_secs(12), async {
                let (mut socket, _) = tokio_tungstenite::connect_async(ws_url).await.unwrap();
                socket
                    .send(tokio_tungstenite::tungstenite::Message::text(
                        json!({
                            "id": 1,
                            "method": "Runtime.evaluate",
                            "params": {
                                "expression": expression,
                                "awaitPromise": true,
                                "returnByValue": true
                            }
                        })
                        .to_string(),
                    ))
                    .await
                    .unwrap();
                while let Some(message) = socket.next().await {
                    let message = message.unwrap();
                    if !message.is_text() {
                        continue;
                    }
                    let value: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
                    if value["id"] == 1 {
                        assert!(value.get("error").is_none(), "{value}");
                        return value["result"]["result"]["value"].clone();
                    }
                }
                panic!("CDP socket closed before Runtime.evaluate response");
            })
            .await
            .unwrap()
        }

        async fn start_browser(
            executable: &Path,
            user_data_dir: &Path,
            library_dir: &Path,
            load_paths: &[PathBuf],
        ) -> (tokio::process::Child, crate::process::CdpInfo) {
            let mut command = tokio::process::Command::new(executable);
            command
                .args([
                    "--headless=new",
                    "--no-first-run",
                    "--no-default-browser-check",
                    "--remote-debugging-port=0",
                    "--disable-background-networking",
                ])
                .arg(format!(
                    "--shardx-extension-library={}",
                    library_dir.display()
                ))
                .arg(format!("--user-data-dir={}", user_data_dir.display()));
            if !load_paths.is_empty() {
                let joined = load_paths
                    .iter()
                    .map(|path| path.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join(",");
                command.arg(format!("--load-extension={joined}"));
            }
            let child = command
                .arg("about:blank")
                .creation_flags(0x08000000)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let endpoint = tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    if let Ok(Some(endpoint)) = crate::browser_cdp::discover(user_data_dir).await {
                        break endpoint;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await
            .unwrap();
            (child, endpoint)
        }

        async fn close_browser(
            mut child: tokio::process::Child,
            endpoint: &crate::process::CdpInfo,
        ) {
            if let Ok((mut socket, _)) =
                tokio_tungstenite::connect_async(&endpoint.web_socket_debugger_url).await
            {
                let _ = socket
                    .send(tokio_tungstenite::tungstenite::Message::text(
                        json!({"id": 1, "method": "Browser.close", "params": {}}).to_string(),
                    ))
                    .await;
            }
            if tokio::time::timeout(Duration::from_secs(8), child.wait())
                .await
                .is_err()
            {
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
        }

        async fn query_extension_sw(
            http_url: &str,
            ext_id: &str,
            wait_for_sw: bool,
        ) -> Option<Value> {
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let attempts = if wait_for_sw { 40 } else { 8 };
            for _ in 0..attempts {
                if let Ok(resp) = client.get(format!("{http_url}/json/list")).send().await {
                    if let Ok(targets) = resp.json::<Vec<Value>>().await {
                        if let Some(ws_url) = targets.iter().find_map(|target| {
                            (target["type"] == "service_worker"
                                && target["url"]
                                    .as_str()
                                    .is_some_and(|url| url.contains(ext_id)))
                            .then(|| target["webSocketDebuggerUrl"].as_str().map(str::to_owned))
                            .flatten()
                        }) {
                            let val = eval_ws(
                                &ws_url,
                                "(async () => ({\
                                    enabled: await chrome.declarativeNetRequest.getEnabledRulesets(),\
                                    storage: await chrome.storage.local.get(null)\
                                }))()",
                            )
                            .await;
                            return Some(val);
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            None
        }

        async fn probe_extension_page(http_url: &str, ext_id: &str) -> bool {
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let target: Value = client
                .put(format!(
                    "{http_url}/json/new?chrome-extension://{ext_id}/check.html"
                ))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            let target_id = target["id"].as_str().unwrap();
            let ws_url = target["webSocketDebuggerUrl"].as_str().unwrap();
            let mut loaded = false;
            for _ in 0..15 {
                let title = eval_ws(ws_url, "document.title").await;
                if title.as_str() == Some("RealDnrFixture") {
                    loaded = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            let _ = client
                .get(format!("{http_url}/json/close/{target_id}"))
                .send()
                .await;
            loaded
        }

        fn build_dnr_source(dir: &Path, version: &str, key: Option<&str>, rule_domain: &str) {
            fs::create_dir_all(dir).unwrap();
            let mut manifest = json!({
                "manifest_version": 3,
                "name": "RealDnrFixture",
                "version": version,
                "permissions": ["declarativeNetRequest", "storage"],
                "background": {"service_worker": "worker.js"},
                "declarative_net_request": {
                    "rule_resources": [
                        {"id": "rs1", "enabled": true, "path": "rules1.json"},
                        {"id": "rs2", "enabled": false, "path": "rules2.json"}
                    ]
                }
            });
            if let Some(key) = key {
                manifest["key"] = Value::String(key.into());
            }
            fs::write(dir.join("manifest.json"), manifest.to_string()).unwrap();
            fs::write(
                dir.join("check.html"),
                "<!doctype html><title>RealDnrFixture</title><p>ok</p>",
            )
            .unwrap();
            fs::write(
                dir.join("worker.js"),
                format!(
                    "chrome.runtime.onInstalled.addListener(() => chrome.storage.local.get('marker', r => {{ if (!r.marker) chrome.storage.local.set({{marker: 'from_{version}'}}); }}));\nchrome.runtime.onStartup.addListener(() => {{}});"
                ),
            )
            .unwrap();
            fs::write(
                dir.join("rules1.json"),
                json!([{"id": 1, "priority": 1, "action": {"type": "block"}, "condition": {"urlFilter": rule_domain}}]).to_string(),
            )
            .unwrap();
            fs::write(
                dir.join("rules2.json"),
                json!([{"id": 1, "priority": 1, "action": {"type": "block"}, "condition": {"urlFilter": format!("two-{rule_domain}")}}]).to_string(),
            )
            .unwrap();
        }

        let test = store::TestStore::new();
        let executable = PathBuf::from(
            std::env::var("SHARDX_TEST_BROWSER").expect("SHARDX_TEST_BROWSER must be set"),
        );
        let src_v1 = test.root.join("src-v1");
        build_dnr_source(&src_v1, "1.0.0", None, "v1.example.test");
        let entry = import(&src_v1).unwrap();
        let installed = path_for(&entry.id).unwrap();
        let key = read_manifest(&installed).unwrap()["key"]
            .as_str()
            .unwrap()
            .to_owned();
        let lib_dir = store::extensions_dir().unwrap();
        let udd_a = profile::user_data_dir("prof-a").unwrap();
        let udd_b = profile::user_data_dir("prof-b").unwrap();

        // 1. Initial v1.0 launch on both profiles via isolated runtime views.
        let paths_a1 =
            prepare_profile_load_paths("prof-a", std::slice::from_ref(&entry.id), &udd_a).unwrap();
        let paths_b1 =
            prepare_profile_load_paths("prof-b", std::slice::from_ref(&entry.id), &udd_b).unwrap();
        let (child_a1, cdp_a1) = start_browser(&executable, &udd_a, &lib_dir, &paths_a1).await;
        let (child_b1, cdp_b1) = start_browser(&executable, &udd_b, &lib_dir, &paths_b1).await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        let sw_a1 = query_extension_sw(&cdp_a1.http_url, &entry.id, true)
            .await
            .unwrap();
        let sw_b1 = query_extension_sw(&cdp_b1.http_url, &entry.id, true)
            .await
            .unwrap();
        assert_eq!(sw_a1["enabled"], json!(["rs1"]));
        assert_eq!(sw_a1["storage"]["marker"], json!("from_1.0.0"));
        assert!(probe_extension_page(&cdp_a1.http_url, &entry.id).await);
        assert_eq!(sw_b1["enabled"], json!(["rs1"]));
        assert_eq!(sw_b1["storage"]["marker"], json!("from_1.0.0"));
        close_browser(child_a1, &cdp_a1).await;
        close_browser(child_b1, &cdp_b1).await;
        assert!(!generated(&installed).exists());
        let cs_v1 = read_secure_preferences(&udd_a).unwrap()["extensions"]["settings"][&entry.id]
            ["dnr_static_ruleset"]["1"]["checksum"]
            .as_i64()
            .unwrap();

        // 2. Upgrade library to v2.0 (changed rules) and launch both profiles concurrently.
        let src_v2 = test.root.join("src-v2");
        build_dnr_source(&src_v2, "2.0.0", Some(&key), "v2-updated.example.test");
        let pkg_v2 = test.root.join("v2.zip");
        fs::write(&pkg_v2, zip_bytes(&src_v2)).unwrap();
        assert!(matches!(
            upsert(&entry.id, &pkg_v2).unwrap(),
            UpsertOutcome::Replaced { ref from, ref to } if from == "1.0.0" && to == "2.0.0"
        ));
        let paths_a2 =
            prepare_profile_load_paths("prof-a", std::slice::from_ref(&entry.id), &udd_a).unwrap();
        let paths_b2 =
            prepare_profile_load_paths("prof-b", std::slice::from_ref(&entry.id), &udd_b).unwrap();
        let (child_a2, cdp_a2) = start_browser(&executable, &udd_a, &lib_dir, &paths_a2).await;
        let (child_b2, cdp_b2) = start_browser(&executable, &udd_b, &lib_dir, &paths_b2).await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        let sw_a2 = query_extension_sw(&cdp_a2.http_url, &entry.id, true)
            .await
            .unwrap();
        let sw_b2 = query_extension_sw(&cdp_b2.http_url, &entry.id, true)
            .await
            .unwrap();
        assert_eq!(sw_a2["enabled"], json!(["rs1"]));
        assert_eq!(sw_a2["storage"]["marker"], json!("from_1.0.0"));
        assert_eq!(sw_b2["enabled"], json!(["rs1"]));
        assert_eq!(sw_b2["storage"]["marker"], json!("from_1.0.0"));
        close_browser(child_a2, &cdp_a2).await;
        close_browser(child_b2, &cdp_b2).await;
        assert!(!generated(&installed).exists());
        let cs_a_v2 = read_secure_preferences(&udd_a).unwrap()["extensions"]["settings"][&entry.id]
            ["dnr_static_ruleset"]["1"]["checksum"]
            .as_i64()
            .unwrap();
        let cs_b_v2 = read_secure_preferences(&udd_b).unwrap()["extensions"]["settings"][&entry.id]
            ["dnr_static_ruleset"]["1"]["checksum"]
            .as_i64()
            .unwrap();
        assert_ne!(cs_a_v2, cs_v1);
        assert_eq!(cs_a_v2, cs_b_v2);

        // 3a. Truncate prof-a's runtime _ruleset1 -> launcher writes sentinel -> browser self-heals.
        let rt_idx1 = generated(&paths_a2[0]).join("_ruleset1");
        fs::write(&rt_idx1, b"").unwrap();
        let paths_a3 =
            prepare_profile_load_paths("prof-a", std::slice::from_ref(&entry.id), &udd_a).unwrap();
        assert_eq!(fs::read(&rt_idx1).unwrap(), DNR_SENTINEL_BYTES);
        let (child_a3, cdp_a3) = start_browser(&executable, &udd_a, &lib_dir, &paths_a3).await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        let sw_a3 = query_extension_sw(&cdp_a3.http_url, &entry.id, true)
            .await
            .unwrap();
        assert_eq!(sw_a3["enabled"], json!(["rs1"]));
        assert_eq!(sw_a3["storage"]["marker"], json!("from_1.0.0"));
        close_browser(child_a3, &cdp_a3).await;
        let healed_bytes = fs::read(&rt_idx1).unwrap();
        assert!(healed_bytes.len() >= 32);

        // 3b. Corrupt body while keeping valid Version=37 header -> Chromium itself reindexes via kErrorChecksumMismatch.
        let corrupt_body = b"---------Version=37corrupted-flatbuffer-payload-padding";
        fs::write(&rt_idx1, corrupt_body).unwrap();
        let paths_a3b =
            prepare_profile_load_paths("prof-a", std::slice::from_ref(&entry.id), &udd_a).unwrap();
        assert_eq!(fs::read(&rt_idx1).unwrap(), corrupt_body);
        let (child_a3b, cdp_a3b) = start_browser(&executable, &udd_a, &lib_dir, &paths_a3b).await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        let sw_a3b = query_extension_sw(&cdp_a3b.http_url, &entry.id, true)
            .await
            .unwrap();
        assert_eq!(sw_a3b["enabled"], json!(["rs1"]));
        assert_eq!(sw_a3b["storage"]["marker"], json!("from_1.0.0"));
        close_browser(child_a3b, &cdp_a3b).await;
        assert_eq!(fs::read(&rt_idx1).unwrap(), healed_bytes);

        // 4. Deselect extension on prof-a -> runtime dir removed & same page probe proves extension unloaded.
        assert!(prepare_profile_load_paths("prof-a", &[], &udd_a)
            .unwrap()
            .is_empty());
        assert!(!profile_runtime_root("prof-a").unwrap().exists());
        let (child_a4, cdp_a4) = start_browser(&executable, &udd_a, &lib_dir, &[]).await;
        tokio::time::sleep(Duration::from_millis(1200)).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let targets: Vec<Value> = client
            .get(format!("{}/json/list", cdp_a4.http_url))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            targets.iter().any(
                |target| target["type"] == "page" && target["webSocketDebuggerUrl"].is_string()
            ),
            "expected live page target in {targets:?}"
        );
        assert!(
            !targets.iter().any(|target| target["url"]
                .as_str()
                .is_some_and(|url| url.contains(&entry.id))),
            "extension target remained loaded after deselection: {targets:?}"
        );
        assert!(!probe_extension_page(&cdp_a4.http_url, &entry.id).await);
        close_browser(child_a4, &cdp_a4).await;
    }
}
