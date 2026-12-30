use crate::{protected_data, settings, store};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::{watch, SemaphorePermit};
use uuid::Uuid;

const PROXY_TEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const PREFERRED_GEO_HEAD_START: std::time::Duration = std::time::Duration::from_secs(2);
const PROXY_TEST_TIMEOUT_ERROR: &str = "proxy test timed out after 5 seconds";
const PROXY_CREDENTIALS_PURPOSE: &[u8] = b"ShardX Launcher/proxy-credentials/v1";
pub const CREDENTIALS_REENTRY_ERROR: &str =
    "proxy credentials are unavailable for this Windows user; re-enter and save the credentials";
pub const TEST_CANCELLED_ERROR: &str = "proxy test cancelled because the proxy changed";
const BULK_TEST_CONCURRENCY: usize = 5;
const BACKGROUND_TEST_CONCURRENCY: usize = 3;
static TEST_CONCURRENCY: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
static BACKGROUND_TEST_LIMIT: std::sync::OnceLock<tokio::sync::Semaphore> =
    std::sync::OnceLock::new();
type ProxyTestJobs = HashMap<(String, Uuid), Arc<ProxyTestJob>>;
static PROXY_TEST_JOBS: OnceLock<Mutex<ProxyTestJobs>> = OnceLock::new();
static PROXY_STORE_LOCK: std::sync::RwLock<()> = std::sync::RwLock::new(());
static PROXY_HISTORY_LOCK: std::sync::RwLock<()> = std::sync::RwLock::new(());

#[derive(Clone, Copy)]
enum TestLane {
    Manual,
    Background,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProxyKind {
    Socks5,
    Http,
    Https,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyEntry {
    #[serde(default)]
    pub id: String,
    #[serde(skip)]
    pub(crate) connection_version: Uuid,
    pub name: String,
    pub kind: ProxyKind,
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    /// True when the disk credential blob belonged to another Windows user.
    #[serde(default)]
    pub credentials_unavailable: bool,
    /// Retains an unreadable DPAPI blob so metadata-only edits never discard it.
    #[serde(skip, default)]
    pub(crate) protected_credentials: Option<protected_data::ProtectedBlob>,
    /// "PL", "US", …
    #[serde(default)]
    pub country: String,
    /// Free-form note.
    #[serde(default)]
    pub notes: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ProxyCredentials {
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ProxyDiskEntry {
    #[serde(default)]
    id: String,
    #[serde(default)]
    connection_version: Uuid,
    name: String,
    kind: ProxyKind,
    host: String,
    port: u16,
    /// Legacy plaintext credential fields, consumed and removed on migration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    password: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    credentials_protected: Option<protected_data::ProtectedBlob>,
    #[serde(default, skip_serializing_if = "is_false")]
    credentials_unavailable: bool,
    #[serde(default)]
    country: String,
    #[serde(default)]
    notes: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct ProxyDiskStore {
    #[serde(default)]
    schema_version: u8,
    #[serde(default)]
    proxies: Vec<ProxyDiskEntry>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProxyMetadata {
    pub id: String,
    pub name: String,
    pub kind: ProxyKind,
    pub host: String,
    pub port: u16,
    pub credentials_configured: bool,
    pub credentials_unavailable: bool,
    pub country: String,
    pub notes: String,
}

#[derive(Debug, Serialize)]
pub struct ProxyCatalogEntry {
    #[serde(flatten)]
    pub metadata: ProxyMetadata,
    pub latest_test: Option<TestSnapshot>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ProxyCredentialsUpdate {
    /// Preserve the encrypted credential blob while changing only metadata.
    #[default]
    Keep,
    /// Replace the blob with these values. Empty values intentionally mean no
    /// proxy authentication, but the caller must make that choice explicitly.
    Replace { username: String, password: String },
    /// Remove proxy credentials from the disk record.
    Clear,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProxySaveRequest {
    #[serde(default)]
    pub id: String,
    pub name: String,
    pub kind: ProxyKind,
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub country: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub credentials: ProxyCredentialsUpdate,
}

impl From<ProxyEntry> for ProxyMetadata {
    fn from(entry: ProxyEntry) -> Self {
        Self {
            id: entry.id,
            name: entry.name,
            kind: entry.kind,
            host: entry.host,
            port: entry.port,
            credentials_configured: !entry.username.is_empty()
                || !entry.password.is_empty()
                || entry.credentials_unavailable,
            credentials_unavailable: entry.credentials_unavailable,
            country: entry.country,
            notes: entry.notes,
        }
    }
}

pub fn metadata(entry: &ProxyEntry) -> ProxyMetadata {
    entry.clone().into()
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn credentials_blob(
    credentials: &ProxyCredentials,
) -> Result<Option<protected_data::ProtectedBlob>> {
    if credentials.username.is_empty() && credentials.password.is_empty() {
        return Ok(None);
    }
    let plaintext = serde_json::to_vec(credentials)?;
    Ok(Some(protected_data::protect(
        PROXY_CREDENTIALS_PURPOSE,
        &plaintext,
    )?))
}

fn entry_from_disk(disk: ProxyDiskEntry) -> Result<ProxyEntry> {
    let protected_credentials = disk.credentials_protected.clone();
    let (username, password, credentials_unavailable) = match disk.credentials_protected {
        Some(value) => match protected_data::unprotect(PROXY_CREDENTIALS_PURPOSE, &value) {
            Ok(plaintext) => {
                let credentials: ProxyCredentials = serde_json::from_slice(&plaintext)
                    .context("protected proxy credentials are malformed")?;
                (credentials.username, credentials.password, false)
            }
            Err(protected_data::UnprotectError::Unavailable) => {
                (String::new(), String::new(), true)
            }
            Err(error) => anyhow::bail!("cannot read protected proxy credentials: {error}"),
        },
        None => (
            disk.username.unwrap_or_default(),
            disk.password.unwrap_or_default(),
            disk.credentials_unavailable,
        ),
    };
    Ok(ProxyEntry {
        id: disk.id,
        connection_version: disk.connection_version,
        name: disk.name,
        kind: disk.kind,
        host: disk.host,
        port: disk.port,
        username,
        password,
        credentials_unavailable,
        protected_credentials,
        country: disk.country,
        notes: disk.notes,
    })
}

fn disk_from_entry(
    entry: &ProxyEntry,
    previous: Option<&ProxyDiskEntry>,
    preserve_existing_credentials: bool,
) -> Result<ProxyDiskEntry> {
    let credentials_protected = if entry.credentials_unavailable {
        Some(
            entry
                .protected_credentials
                .clone()
                .or_else(|| previous.and_then(|disk| disk.credentials_protected.clone()))
                .ok_or_else(|| anyhow::anyhow!(CREDENTIALS_REENTRY_ERROR))?,
        )
    } else if preserve_existing_credentials {
        match entry.protected_credentials.clone() {
            Some(credentials) => Some(credentials),
            None => credentials_blob(&ProxyCredentials {
                username: entry.username.clone(),
                password: entry.password.clone(),
            })?,
        }
    } else {
        credentials_blob(&ProxyCredentials {
            username: entry.username.clone(),
            password: entry.password.clone(),
        })?
    };
    Ok(ProxyDiskEntry {
        id: entry.id.clone(),
        connection_version: entry.connection_version,
        name: entry.name.clone(),
        kind: entry.kind.clone(),
        host: entry.host.clone(),
        port: entry.port,
        username: None,
        password: None,
        credentials_protected,
        credentials_unavailable: entry.credentials_unavailable,
        country: entry.country.clone(),
        notes: entry.notes.clone(),
    })
}

fn disk_from_store(
    store_data: &ProxyStore,
    previous: Option<&ProxyDiskStore>,
    clear_credentials_for: Option<&str>,
) -> Result<ProxyDiskStore> {
    Ok(ProxyDiskStore {
        schema_version: 1,
        proxies: store_data
            .proxies
            .iter()
            .map(|entry| {
                let prior = previous.and_then(|store| {
                    store
                        .proxies
                        .iter()
                        .find(|candidate| candidate.id == entry.id)
                });
                disk_from_entry(
                    entry,
                    prior,
                    clear_credentials_for != Some(entry.id.as_str()),
                )
            })
            .collect::<Result<Vec<_>>>()?,
    })
}

fn disk_has_legacy_credentials(disk: &ProxyDiskStore) -> bool {
    disk.schema_version != 1
        || disk
            .proxies
            .iter()
            .any(|entry| entry.username.is_some() || entry.password.is_some())
}

pub fn serialize_protected_inline_entry(entry: &ProxyEntry) -> Result<serde_json::Value> {
    serde_json::to_value(disk_from_entry(entry, None, false)?).map_err(Into::into)
}

pub fn serialize_protected_backup_entry(entry: &ProxyEntry) -> Result<Vec<u8>> {
    serde_json::to_vec_pretty(&disk_from_entry(entry, None, false)?).map_err(Into::into)
}

pub fn deserialize_backup_entry(bytes: &[u8], version: u32) -> Result<ProxyEntry> {
    if version == 2 {
        let mut entry: ProxyEntry = serde_json::from_slice(bytes)?;
        entry.credentials_unavailable = false;
        entry.protected_credentials = None;
        return Ok(entry);
    }
    entry_from_disk(serde_json::from_slice(bytes)?)
}

pub mod protected_proxy_serde {
    use super::*;

    pub fn serialize<S>(
        entry: &Option<ProxyEntry>,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        entry
            .as_ref()
            .map(|entry| disk_from_entry(entry, None, false))
            .transpose()
            .map_err(serde::ser::Error::custom)?
            .serialize(serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> std::result::Result<Option<ProxyEntry>, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Option::<ProxyDiskEntry>::deserialize(deserializer)?
            .map(entry_from_disk)
            .transpose()
            .map_err(serde::de::Error::custom)
    }
}

pub struct PreparedProxyTest {
    entry: ProxyEntry,
    preview: Option<TestSnapshot>,
}

struct ProxyTestJob {
    manual: watch::Sender<bool>,
    result: watch::Sender<Option<std::result::Result<TestSnapshot, String>>>,
}

fn prepare_proxy_tests(entries: Vec<ProxyEntry>) -> Vec<PreparedProxyTest> {
    entries
        .into_iter()
        .map(|entry| PreparedProxyTest {
            entry,
            preview: None,
        })
        .collect()
}

fn same_connection(left: &ProxyEntry, right: &ProxyEntry) -> bool {
    left.kind == right.kind
        && left.host == right.host
        && left.port == right.port
        && left.username == right.username
        && left.password == right.password
        && left.credentials_unavailable == right.credentials_unavailable
        && (!left.credentials_unavailable
            || left.protected_credentials == right.protected_credentials)
}

type ProxyDuplicateKey = (ProxyKind, String, u16, String);

fn normalized_host_key(host: &str) -> String {
    let host = host.trim();
    let unbracketed = host
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(ip) = unbracketed.parse::<std::net::IpAddr>() {
        return ip.to_string();
    }
    host.trim_end_matches('.').to_ascii_lowercase()
}

fn duplicate_key(entry: &ProxyEntry) -> ProxyDuplicateKey {
    (
        entry.kind.clone(),
        normalized_host_key(&entry.host),
        entry.port,
        entry.username.clone(),
    )
}

fn validate_host(host: &str) -> Result<()> {
    if host.is_empty() {
        anyhow::bail!("host is required");
    }
    if host
        .chars()
        .any(|character| character.is_whitespace() || character.is_control())
    {
        anyhow::bail!("host must not contain whitespace or control characters");
    }

    if host.starts_with('[') || host.ends_with(']') {
        let inner = host
            .strip_prefix('[')
            .and_then(|value| value.strip_suffix(']'))
            .ok_or_else(|| anyhow::anyhow!("IPv6 host must use matching brackets"))?;
        inner
            .parse::<std::net::Ipv6Addr>()
            .map_err(|_| anyhow::anyhow!("invalid IPv6 address"))?;
        return Ok(());
    }
    if host.contains('[') || host.contains(']') {
        anyhow::bail!("invalid host brackets");
    }
    if host.contains(':') {
        anyhow::bail!("IPv6 addresses must be enclosed in brackets");
    }
    url::Host::parse(host).map_err(|_| anyhow::anyhow!("invalid IP address or hostname"))?;
    Ok(())
}

fn endpoint_name(host: &str, port: u16) -> String {
    format!("{host}:{port}")
}

fn normalize_entry(mut entry: ProxyEntry) -> Result<ProxyEntry> {
    entry.host = entry.host.trim().to_string();
    validate_host(&entry.host)?;
    if entry.port == 0 {
        anyhow::bail!("port must be between 1 and 65535");
    }
    if entry.username.chars().any(char::is_control) || entry.password.chars().any(char::is_control)
    {
        anyhow::bail!("credentials must not contain control characters");
    }
    if entry.username.is_empty() && !entry.password.is_empty() {
        anyhow::bail!("password requires a username");
    }
    if matches!(entry.kind, ProxyKind::Socks5)
        && (entry.username.len() > u8::MAX as usize || entry.password.len() > u8::MAX as usize)
    {
        anyhow::bail!("SOCKS5 username and password must each be at most 255 bytes");
    }

    entry.country = entry.country.trim().to_ascii_uppercase();
    if entry.country == "—" {
        entry.country.clear();
    }
    if !entry.country.is_empty()
        && (entry.country.len() != 2
            || !entry.country.bytes().all(|byte| byte.is_ascii_alphabetic()))
    {
        anyhow::bail!("country must be a two-letter code");
    }

    if entry.name.is_empty() {
        entry.name = endpoint_name(&entry.host, entry.port);
    }
    Ok(entry)
}

fn credentials_available(entry: &ProxyEntry) -> Result<()> {
    if entry.credentials_unavailable {
        anyhow::bail!(CREDENTIALS_REENTRY_ERROR);
    }
    Ok(())
}

impl ProxyEntry {
    /// Build `--proxy-server=<scheme>://[user:pass@]host:port` for ShardX.
    pub fn to_proxy_server_arg(&self) -> String {
        let scheme = match self.kind {
            ProxyKind::Socks5 => "socks5",
            ProxyKind::Http => "http",
            ProxyKind::Https => "https",
        };
        let host_port = format!("{}:{}", self.host, self.port);
        if self.username.is_empty() && self.password.is_empty() {
            format!("{scheme}://{host_port}")
        } else {
            let user =
                url::form_urlencoded::byte_serialize(self.username.as_bytes()).collect::<String>();
            let pass =
                url::form_urlencoded::byte_serialize(self.password.as_bytes()).collect::<String>();
            format!("{scheme}://{user}:{pass}@{host_port}")
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ProxyStore {
    #[serde(default)]
    pub proxies: Vec<ProxyEntry>,
}

fn load_disk_unlocked() -> Result<Option<ProxyDiskStore>> {
    let path = store::proxies_path()?;
    if !path.exists() {
        return Ok(None);
    }
    Ok(Some(store::load_json_with_backup(&path)?))
}

fn load_unlocked() -> Result<ProxyStore> {
    let Some(disk) = load_disk_unlocked()? else {
        return Ok(ProxyStore::default());
    };
    let proxies = disk
        .proxies
        .into_iter()
        .map(entry_from_disk)
        .collect::<Result<Vec<_>>>()?;
    Ok(ProxyStore { proxies })
}

pub fn load() -> Result<ProxyStore> {
    let _guard = PROXY_STORE_LOCK
        .write()
        .map_err(|_| anyhow::anyhow!("proxy store lock poisoned"))?;
    let disk = load_disk_unlocked()?;
    let store_data = match disk.as_ref() {
        Some(disk) => ProxyStore {
            proxies: disk
                .proxies
                .clone()
                .into_iter()
                .map(entry_from_disk)
                .collect::<Result<Vec<_>>>()?,
        },
        None => ProxyStore::default(),
    };
    if disk.as_ref().is_some_and(disk_has_legacy_credentials) {
        save(&store_data)?;
    }
    Ok(store_data)
}

fn save(s: &ProxyStore) -> Result<()> {
    save_with_credential_policy(s, None)
}

fn save_with_credential_policy(s: &ProxyStore, clear_credentials_for: Option<&str>) -> Result<()> {
    let previous = load_disk_unlocked()?;
    let disk = disk_from_store(s, previous.as_ref(), clear_credentials_for)?;
    let body = serde_json::to_vec_pretty(&disk)?;
    store::atomic_write_sensitive(&store::proxies_path()?, &body)
}

pub fn list() -> Result<Vec<ProxyEntry>> {
    Ok(load()?.proxies)
}

pub(crate) fn validate_workspace_proxy_data(bytes: &[u8]) -> Result<Vec<String>> {
    let disk: ProxyDiskStore = serde_json::from_slice(bytes)?;
    disk.proxies
        .into_iter()
        .map(|stored| {
            let proxy = entry_from_disk(stored)?;
            anyhow::ensure!(
                !proxy.credentials_unavailable,
                "A proxy credential cannot be unlocked by this Windows user"
            );
            anyhow::ensure!(!proxy.id.is_empty(), "Missing proxy ID");
            Ok(proxy.id)
        })
        .collect()
}

pub fn restore_store_snapshot_unlocked(snapshot: Option<&[u8]>) -> Result<()> {
    let path = store::proxies_path()?;
    match snapshot {
        Some(bytes) => store::atomic_write_sensitive(&path, bytes)?,
        None if path.exists() => fs::remove_file(path)?,
        None => {}
    }
    Ok(())
}

pub fn upsert_with_status(
    request: ProxySaveRequest,
) -> Result<(ProxyEntry, bool, bool, Option<PreparedProxyTest>)> {
    let _resource_guard = crate::process::lock_profile_resources()?;
    if !request.id.is_empty() {
        crate::profile::ensure_proxy_not_active(&request.id)?;
    }
    let _guard = PROXY_STORE_LOCK
        .write()
        .map_err(|_| anyhow::anyhow!("proxy store lock poisoned"))?;
    let mut s = load_unlocked()?;
    let existing_index = s.proxies.iter().position(|proxy| proxy.id == request.id);
    let existing = existing_index.and_then(|index| s.proxies.get(index));
    let name = if existing.is_some_and(|proxy| proxy.name == request.name) {
        request.name
    } else {
        crate::display_name::normalize_optional(&request.name)?.to_string()
    };
    let mut entry = ProxyEntry {
        id: request.id,
        connection_version: existing.map_or_else(Uuid::new_v4, |proxy| proxy.connection_version),
        name,
        kind: request.kind,
        host: request.host,
        port: request.port,
        username: String::new(),
        password: String::new(),
        credentials_unavailable: false,
        protected_credentials: None,
        country: request.country,
        notes: request.notes,
    };
    let clear_credentials = matches!(&request.credentials, ProxyCredentialsUpdate::Clear);
    match request.credentials {
        ProxyCredentialsUpdate::Keep => {
            if let Some(existing) = existing {
                entry.username = existing.username.clone();
                entry.password = existing.password.clone();
                entry.credentials_unavailable = existing.credentials_unavailable;
                entry.protected_credentials = existing.protected_credentials.clone();
            }
        }
        ProxyCredentialsUpdate::Replace { username, password } => {
            entry.username = username;
            entry.password = password;
        }
        ProxyCredentialsUpdate::Clear => {}
    }
    entry = normalize_entry(entry)?;
    let key = duplicate_key(&entry);
    if s.proxies
        .iter()
        .any(|proxy| proxy.id != entry.id && duplicate_key(proxy) == key)
    {
        anyhow::bail!("proxy already exists with the same type, host, port, and username");
    }
    if entry.id.is_empty() {
        entry.id = uuid::Uuid::new_v4().to_string();
    }
    let existing_index = s.proxies.iter().position(|proxy| proxy.id == entry.id);
    let created = existing_index.is_none();
    let connection_changed =
        existing_index.is_none_or(|index| !same_connection(&s.proxies[index], &entry));
    if connection_changed && !created {
        entry.connection_version = Uuid::new_v4();
    }
    let changed = existing_index
        .map(|index| s.proxies[index] != entry)
        .unwrap_or(true);

    if let Some(index) = existing_index {
        if changed {
            s.proxies[index] = entry.clone();
        }
    } else {
        s.proxies.push(entry.clone());
    }
    if changed {
        save_with_credential_policy(&s, clear_credentials.then_some(entry.id.as_str()))?;
    }
    let test = connection_changed.then(|| PreparedProxyTest {
        entry: entry.clone(),
        preview: None,
    });
    Ok((entry, created, changed, test))
}

fn insert_or_reuse_dedup(
    store_data: &mut ProxyStore,
    mut entry: ProxyEntry,
) -> Result<(ProxyEntry, bool)> {
    entry = normalize_entry(entry)?;
    let key = duplicate_key(&entry);
    for existing in store_data
        .proxies
        .iter()
        .filter(|proxy| duplicate_key(proxy) == key)
    {
        // A DPAPI blob that cannot be read in this Windows account is not
        // equivalent to an unauthenticated proxy with an empty username. Reuse
        // it only when the exact opaque credential record already exists.
        if existing.credentials_unavailable || entry.credentials_unavailable {
            if existing.credentials_unavailable
                && entry.credentials_unavailable
                && existing.protected_credentials == entry.protected_credentials
            {
                return Ok((existing.clone(), false));
            }
            continue;
        }
        if existing.password != entry.password {
            anyhow::bail!(
                "proxy already exists with the same type, host, port, and username but a different password"
            );
        }
        return Ok((existing.clone(), false));
    }
    if entry.id.is_empty() || store_data.proxies.iter().any(|proxy| proxy.id == entry.id) {
        entry.id = uuid::Uuid::new_v4().to_string();
    }
    entry.connection_version = Uuid::new_v4();
    store_data.proxies.push(entry.clone());
    Ok((entry, true))
}

/// Upsert that reuses an entry with the same endpoint and credentials.
pub fn upsert_dedup(entry: ProxyEntry) -> Result<ProxyEntry> {
    let _guard = PROXY_STORE_LOCK
        .write()
        .map_err(|_| anyhow::anyhow!("proxy store lock poisoned"))?;
    let mut store_data = load_unlocked()?;
    let (stored, created) = insert_or_reuse_dedup(&mut store_data, entry)?;
    if created {
        save(&store_data)?;
    }
    Ok(stored)
}

/// Resolve and persist all proxy bindings for a complete-profile restore as
/// one transaction. Holding the proxy write lock through `commit` prevents a
/// failed restore from rolling back an unrelated concurrent proxy mutation.
pub fn with_restored_proxy_bindings<T>(
    entries: Vec<Option<ProxyEntry>>,
    commit: impl FnOnce(Vec<Option<String>>) -> Result<T>,
) -> Result<T> {
    let _guard = PROXY_STORE_LOCK
        .write()
        .map_err(|_| anyhow::anyhow!("proxy store lock poisoned"))?;
    let path = store::proxies_path()?;
    let snapshot = if path.exists() {
        Some(fs::read(&path)?)
    } else {
        None
    };
    let mut store_data = load_unlocked()?;
    let mut changed = false;
    let mut binding_ids = Vec::with_capacity(entries.len());
    for entry in entries {
        match entry {
            Some(entry) => {
                let (stored, created) = insert_or_reuse_dedup(&mut store_data, entry)?;
                changed |= created;
                binding_ids.push(Some(stored.id));
            }
            None => binding_ids.push(None),
        }
    }

    if changed {
        if let Err(error) = save(&store_data) {
            return match restore_store_snapshot_unlocked(snapshot.as_deref()) {
                Ok(()) => Err(error),
                Err(rollback) => Err(anyhow::anyhow!(
                    "{error}; proxy rollback was incomplete: {rollback}"
                )),
            };
        }
    }

    match commit(binding_ids) {
        Ok(value) => Ok(value),
        Err(error) if changed => match restore_store_snapshot_unlocked(snapshot.as_deref()) {
            Ok(()) => Err(error),
            Err(rollback) => Err(anyhow::anyhow!(
                "{error}; proxy rollback was incomplete: {rollback}"
            )),
        },
        Err(error) => Err(error),
    }
}

pub fn delete(id: &str) -> Result<()> {
    let _resource_guard = crate::process::lock_profile_resources()?;
    crate::profile::ensure_proxy_not_active(id)?;
    // Every operation that needs both files acquires history before store.
    let _history_guard = PROXY_HISTORY_LOCK
        .write()
        .map_err(|_| anyhow::anyhow!("proxy history lock poisoned"))?;
    let _store_guard = PROXY_STORE_LOCK
        .write()
        .map_err(|_| anyhow::anyhow!("proxy store lock poisoned"))?;
    let mut s = load_unlocked()?;
    s.proxies.retain(|p| p.id != id);
    save(&s)?;
    let mut hs = load_history_unlocked()?;
    if hs.tests_by_proxy.remove(id).is_some() {
        save_history(&hs)?;
    }
    Ok(())
}

pub fn get(id: &str) -> Result<Option<ProxyEntry>> {
    Ok(load()?.proxies.into_iter().find(|p| p.id == id))
}

/// SOCKS5/HTTP CONNECT probe; returns RTT in ms on success.
pub async fn probe(entry: &ProxyEntry) -> Result<u128> {
    credentials_available(entry)?;
    tokio::time::timeout(PROXY_TEST_TIMEOUT, probe_inner(entry))
        .await
        .context(PROXY_TEST_TIMEOUT_ERROR)?
}

#[derive(Debug)]
enum Socks5HandshakeError {
    Protocol(anyhow::Error),
    Transport(anyhow::Error),
}

impl std::fmt::Display for Socks5HandshakeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Protocol(error) | Self::Transport(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for Socks5HandshakeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Protocol(error) | Self::Transport(error) => Some(error.as_ref()),
        }
    }
}

async fn socks5_handshake(
    stream: &mut tokio::net::TcpStream,
    entry: &ProxyEntry,
) -> Result<(), Socks5HandshakeError> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // RFC 1928 §3: offer only the configured method.
    let method = if entry.username.is_empty() {
        0x00
    } else {
        0x02
    };
    stream
        .write_all(&[0x05, 0x01, method])
        .await
        .map_err(|error| Socks5HandshakeError::Transport(error.into()))?;
    let mut response = [0u8; 2];
    stream
        .read_exact(&mut response)
        .await
        .map_err(|error| Socks5HandshakeError::Transport(error.into()))?;
    if response[0] != 0x05 {
        return Err(Socks5HandshakeError::Protocol(anyhow::anyhow!(
            "not SOCKS5"
        )));
    }
    if response[1] == 0xFF {
        return Err(Socks5HandshakeError::Protocol(anyhow::anyhow!(
            "no acceptable auth method"
        )));
    }
    if response[1] != method {
        return Err(Socks5HandshakeError::Protocol(anyhow::anyhow!(
            "SOCKS5 authentication method rejected (method={:#x})",
            response[1]
        )));
    }
    if method == 0x02 {
        // RFC 1929 user/pass sub-negotiation.
        let mut request = vec![0x01, entry.username.len() as u8];
        request.extend_from_slice(entry.username.as_bytes());
        request.push(entry.password.len() as u8);
        request.extend_from_slice(entry.password.as_bytes());
        stream
            .write_all(&request)
            .await
            .map_err(|error| Socks5HandshakeError::Transport(error.into()))?;
        stream
            .read_exact(&mut response)
            .await
            .map_err(|error| Socks5HandshakeError::Transport(error.into()))?;
        if response != [0x01, 0x00] {
            return Err(Socks5HandshakeError::Protocol(anyhow::anyhow!(
                "auth failed"
            )));
        }
    }
    Ok(())
}

async fn probe_inner(entry: &ProxyEntry) -> Result<u128> {
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio::time::Instant;

    async fn probe_connect<S>(stream: &mut S, entry: &ProxyEntry) -> Result<()>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        let mut req = String::from(
            "CONNECT example.com:443 HTTP/1.1\r\n\
             Host: example.com:443\r\n",
        );
        if !entry.username.is_empty() || !entry.password.is_empty() {
            let creds = format!("{}:{}", entry.username, entry.password);
            let encoded = STANDARD.encode(creds.as_bytes());
            req.push_str(&format!("Proxy-Authorization: Basic {encoded}\r\n"));
        }
        req.push_str("Proxy-Connection: keep-alive\r\n\r\n");
        stream.write_all(req.as_bytes()).await?;

        let mut buf = Vec::with_capacity(512);
        let mut tmp = [0u8; 256];
        let head: String = loop {
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                break String::from_utf8_lossy(&buf).to_string();
            }
            buf.extend_from_slice(&tmp[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 4096 {
                break String::from_utf8_lossy(&buf).to_string();
            }
        };
        let first_line = head.lines().next().unwrap_or("");
        if !first_line.starts_with("HTTP/1.1 200") && !first_line.starts_with("HTTP/1.0 200") {
            anyhow::bail!("CONNECT failed: {first_line}");
        }
        Ok(())
    }

    let started = Instant::now();
    let addr = format!("{}:{}", entry.host, entry.port);
    let mut stream = TcpStream::connect(&addr).await.context("connect failed")?;

    match entry.kind {
        ProxyKind::Socks5 => socks5_handshake(&mut stream, entry).await?,
        ProxyKind::Http => probe_connect(&mut stream, entry).await?,
        ProxyKind::Https => {
            use rustls::pki_types::ServerName;
            use std::sync::Arc;
            use tokio_rustls::TlsConnector;

            let mut roots = rustls::RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            let config = rustls::ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth();
            let server_name = ServerName::try_from(entry.host.clone())
                .map_err(|_| anyhow::anyhow!("HTTPS proxy host is not a valid TLS server name"))?;
            let connector = TlsConnector::from(Arc::new(config));
            let mut tls = connector
                .connect(server_name, stream)
                .await
                .context("TLS handshake with HTTPS proxy failed")?;
            probe_connect(&mut tls, entry).await?;
        }
    }
    Ok(started.elapsed().as_millis())
}

// ---- Bulk import ----
//
// Accepted: socks5://user:pass@host:port, user:pass@host:port,
//           host:port:user:pass, host:port. `#` lines and trailing `# country=X note=Y`
//           supported. SOCKS5 default kind when scheme missing.

#[derive(Debug, Clone, Serialize)]
pub struct BulkParseIssue {
    pub line: usize,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BulkParsePreview {
    pub entries: Vec<ProxyEntry>,
    pub invalid: Vec<BulkParseIssue>,
    pub duplicate_lines: usize,
    pub existing_duplicates: usize,
}

/// Parse a single proxy line for inline (unsaved) use by the API.
pub fn parse_single(line: &str) -> Option<ProxyEntry> {
    parse_one_checked(line.trim(), &ProxyKind::Socks5).ok()
}

fn parse_bulk_against(
    text: &str,
    default_kind: ProxyKind,
    existing: &[ProxyEntry],
) -> BulkParsePreview {
    let existing_keys: HashSet<ProxyDuplicateKey> = existing.iter().map(duplicate_key).collect();
    let mut seen = HashSet::new();
    let mut entries = Vec::new();
    let mut invalid = Vec::new();
    let mut duplicate_lines = 0usize;
    let mut existing_duplicates = 0usize;

    for (index, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        match parse_one_checked(line, &default_kind) {
            Ok(entry) => {
                let key = duplicate_key(&entry);
                if existing_keys.contains(&key) {
                    existing_duplicates += 1;
                } else if !seen.insert(key) {
                    duplicate_lines += 1;
                } else {
                    entries.push(entry);
                }
            }
            Err(error) => invalid.push(BulkParseIssue {
                line: index + 1,
                reason: error.to_string(),
            }),
        }
    }

    BulkParsePreview {
        entries,
        invalid,
        duplicate_lines,
        existing_duplicates,
    }
}

pub fn preview_bulk(text: &str, default_kind: ProxyKind) -> Result<BulkParsePreview> {
    let existing = load()?.proxies;
    Ok(parse_bulk_against(text, default_kind, &existing))
}

#[derive(Serialize)]
pub struct BulkPreviewSession {
    pub session: Uuid,
    #[serde(flatten)]
    pub preview: BulkParsePreview,
}

struct PreviewEntry {
    proxy: ProxyEntry,
    test: Option<(std::time::Instant, TestSnapshot)>,
}

struct PreviewSession {
    entries: HashMap<String, PreviewEntry>,
    last_used: std::time::Instant,
}

static PREVIEW_SESSIONS: OnceLock<Mutex<HashMap<Uuid, PreviewSession>>> = OnceLock::new();
const PREVIEW_RESULT_TTL: std::time::Duration = std::time::Duration::from_secs(120);
const PREVIEW_SESSION_TTL: std::time::Duration = std::time::Duration::from_secs(1800);

pub fn open_bulk_preview(text: &str, kind: ProxyKind) -> Result<BulkPreviewSession> {
    let preview = preview_bulk(text, kind)?;
    let session = Uuid::new_v4();
    if preview.invalid.is_empty() && !preview.entries.is_empty() {
        let entries = preview
            .entries
            .iter()
            .cloned()
            .map(|proxy| (proxy.id.clone(), PreviewEntry { proxy, test: None }))
            .collect();
        let mut sessions = PREVIEW_SESSIONS
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .map_err(|_| anyhow::anyhow!("proxy preview lock poisoned"))?;
        sessions.retain(|_, preview| preview.last_used.elapsed() < PREVIEW_SESSION_TTL);
        sessions.insert(
            session,
            PreviewSession {
                entries,
                last_used: std::time::Instant::now(),
            },
        );
    }
    Ok(BulkPreviewSession { session, preview })
}

pub fn close_bulk_preview(session: Uuid) {
    if let Some(sessions) = PREVIEW_SESSIONS.get() {
        if let Ok(mut sessions) = sessions.lock() {
            sessions.remove(&session);
        }
    }
}

pub async fn test_bulk_preview(session: Uuid, id: &str) -> Result<TestSnapshot> {
    let sessions = PREVIEW_SESSIONS.get_or_init(|| Mutex::new(HashMap::new()));
    let proxy = {
        let mut sessions = sessions
            .lock()
            .map_err(|_| anyhow::anyhow!("proxy preview lock poisoned"))?;
        let preview = sessions
            .get_mut(&session)
            .context("proxy import preview closed")?;
        preview.last_used = std::time::Instant::now();
        preview
            .entries
            .get(id)
            .context("proxy import preview entry unavailable")?
            .proxy
            .clone()
    };
    let (_manual, priority) = watch::channel(true);
    let _permits = acquire_test_capacity(priority).await?;
    let mut snapshot = collect_test_snapshot(&proxy).await?;
    snapshot.first_seen = snapshot.last_seen.clone();
    if let Some(entry) = sessions
        .lock()
        .map_err(|_| anyhow::anyhow!("proxy preview lock poisoned"))?
        .get_mut(&session)
        .and_then(|preview| preview.entries.get_mut(id))
    {
        entry.test = Some((std::time::Instant::now(), snapshot.clone()));
    }
    Ok(snapshot)
}

pub fn attach_preview_results(session: Uuid, tests: &mut [PreparedProxyTest]) {
    let preview = PREVIEW_SESSIONS
        .get()
        .and_then(|sessions| sessions.lock().ok()?.remove(&session));
    let Some(mut preview) = preview else {
        return;
    };
    for request in tests {
        if let Some(entry) = preview.entries.remove(&request.entry.id) {
            if let Some((tested_at, snapshot)) = entry.test {
                if same_connection(&entry.proxy, &request.entry)
                    && tested_at.elapsed() < PREVIEW_RESULT_TTL
                {
                    request.preview = Some(snapshot);
                }
            }
        }
    }
}

pub fn parse_bulk_strict(text: &str, default_kind: ProxyKind) -> Result<Vec<ProxyEntry>> {
    let preview = parse_bulk_against(text, default_kind, &[]);
    if !preview.invalid.is_empty() {
        let details = preview
            .invalid
            .iter()
            .take(5)
            .map(|issue| format!("line {}: {}", issue.line, issue.reason))
            .collect::<Vec<_>>()
            .join("; ");
        let remaining = preview.invalid.len().saturating_sub(5);
        if remaining > 0 {
            anyhow::bail!("invalid proxy lines: {details}; and {remaining} more");
        }
        anyhow::bail!("invalid proxy lines: {details}");
    }
    if preview.entries.is_empty() {
        anyhow::bail!("no valid proxy lines found");
    }
    Ok(preview.entries)
}

fn parse_one_checked(line: &str, default_kind: &ProxyKind) -> Result<ProxyEntry> {
    // Optional trailing `# country=US note=foo`.
    let (main, comment) = match line.find('#') {
        Some(i) => (line[..i].trim(), Some(line[i + 1..].trim())),
        None => (line, None),
    };
    if main.is_empty() {
        anyhow::bail!("proxy endpoint is empty");
    }
    let (kind, rest) = if let Some(r) = main.strip_prefix("socks5://") {
        (ProxyKind::Socks5, r)
    } else if let Some(r) = main.strip_prefix("https://") {
        (ProxyKind::Https, r)
    } else if let Some(r) = main.strip_prefix("http://") {
        (ProxyKind::Http, r)
    } else if main.contains("://") {
        anyhow::bail!("unsupported proxy scheme");
    } else {
        (default_kind.clone(), main)
    };

    let (host_part, user, pass) = if let Some((u, hp)) = rest.rsplit_once('@') {
        if u.contains('@') {
            anyhow::bail!("credentials contain an unescaped @ character");
        }
        let (un, pw) = u.split_once(':').unwrap_or((u, ""));
        (hp.to_string(), un.to_string(), pw.to_string())
    } else if rest.starts_with('[') {
        (rest.to_string(), String::new(), String::new())
    } else {
        // host:port or host:port:user:pass
        let parts: Vec<&str> = rest.split(':').collect();
        match parts.len() {
            2 => (rest.to_string(), String::new(), String::new()),
            4 => (
                format!("{}:{}", parts[0], parts[1]),
                parts[2].to_string(),
                parts[3].to_string(),
            ),
            _ => (rest.to_string(), String::new(), String::new()),
        }
    };

    let (host, port_s) = host_part
        .rsplit_once(':')
        .ok_or_else(|| anyhow::anyhow!("missing port"))?;
    let port: u16 = port_s
        .parse()
        .map_err(|_| anyhow::anyhow!("port must be between 1 and 65535"))?;
    let mut country = String::new();
    let mut notes = String::new();
    if let Some(c) = comment {
        for kv in c.split_whitespace() {
            if let Some(v) = kv.strip_prefix("country=") {
                country = v.to_string();
            } else if let Some(v) = kv.strip_prefix("note=") {
                notes = v.to_string();
            }
        }
    }
    normalize_entry(ProxyEntry {
        id: Uuid::new_v4().to_string(),
        connection_version: Uuid::nil(),
        name: String::new(),
        kind,
        host: host.to_string(),
        port,
        username: user,
        password: pass,
        credentials_unavailable: false,
        protected_credentials: None,
        country,
        notes,
    })
}

/// Save many entries; validates the whole batch, then returns the entries that
/// were actually added so callers can schedule post-save work for only those.
pub fn bulk_save_with_entries(
    entries: Vec<ProxyEntry>,
) -> Result<(Vec<ProxyEntry>, Vec<PreparedProxyTest>)> {
    let entries = entries
        .into_iter()
        .enumerate()
        .map(|(index, mut entry)| {
            (|| {
                if entry.name != endpoint_name(entry.host.trim(), entry.port) {
                    entry.name = crate::display_name::normalize_optional(&entry.name)?.to_string();
                }
                normalize_entry(entry)
            })()
            .with_context(|| format!("entry {} is invalid", index + 1))
        })
        .collect::<Result<Vec<_>>>()?;
    let _guard = PROXY_STORE_LOCK
        .write()
        .map_err(|_| anyhow::anyhow!("proxy store lock poisoned"))?;
    let mut store_data = load_unlocked()?;
    let mut seen: HashSet<ProxyDuplicateKey> =
        store_data.proxies.iter().map(duplicate_key).collect();
    let mut added = Vec::new();
    for mut e in entries {
        if !seen.insert(duplicate_key(&e)) {
            continue;
        }
        if e.id.is_empty() || store_data.proxies.iter().any(|proxy| proxy.id == e.id) {
            e.id = uuid::Uuid::new_v4().to_string();
        }
        e.connection_version = Uuid::new_v4();
        store_data.proxies.push(e.clone());
        added.push(e);
    }
    save(&store_data)?;
    let tests = prepare_proxy_tests(added.clone());
    Ok((added, tests))
}

pub fn prepare_saved_proxy_tests(ids: Option<&HashSet<String>>) -> Result<Vec<PreparedProxyTest>> {
    Ok(prepare_proxy_tests(
        list()?
            .into_iter()
            .filter(|entry| ids.is_none_or(|ids| ids.contains(&entry.id)))
            .collect(),
    ))
}

pub(crate) fn renew_restored_connections(path: &std::path::Path) -> Result<HashSet<String>> {
    let mut disk: ProxyDiskStore = serde_json::from_slice(&fs::read(path)?)?;
    for proxy in &mut disk.proxies {
        proxy.connection_version = Uuid::new_v4();
    }
    fs::write(path, serde_json::to_vec_pretty(&disk)?)?;
    Ok(disk.proxies.into_iter().map(|proxy| proxy.id).collect())
}

#[cfg(test)]
mod bulk_import_tests {
    use super::*;

    fn entry(kind: ProxyKind, host: &str, port: u16, username: &str) -> ProxyEntry {
        ProxyEntry {
            id: String::new(),
            connection_version: Uuid::nil(),
            name: String::new(),
            kind,
            host: host.to_string(),
            port,
            username: username.to_string(),
            password: String::new(),
            credentials_unavailable: false,
            protected_credentials: None,
            country: String::new(),
            notes: String::new(),
        }
    }

    #[test]
    fn edits_preserve_legacy_names_and_bulk_import_keeps_endpoint_labels() {
        let _test = store::TestStore::new();
        let mut legacy = entry(ProxyKind::Socks5, "legacy.example", 1080, "");
        legacy.name = "\u{4ee3}\u{7406}:legacy".into();
        let legacy = upsert_dedup(legacy).unwrap();
        let request = |name: &str| ProxySaveRequest {
            id: legacy.id.clone(),
            name: name.into(),
            kind: legacy.kind.clone(),
            host: legacy.host.clone(),
            port: legacy.port,
            country: "US".into(),
            notes: "updated".into(),
            credentials: ProxyCredentialsUpdate::Keep,
        };
        let (saved, ..) = upsert_with_status(request(&legacy.name)).unwrap();
        assert_eq!(saved.name, legacy.name);
        assert_eq!(saved.notes, "updated");
        assert!(upsert_with_status(request("New:Invalid")).is_err());
        let (saved, ..) = upsert_with_status(request("  New_Name (v2.0)  ")).unwrap();
        assert_eq!(saved.name, "New_Name (v2.0)");
        let (saved, ..) = upsert_with_status(request("  ")).unwrap();
        assert_eq!(saved.name, "legacy.example:1080");

        let endpoint = parse_single("socks5://[2001:db8::2]:1080").unwrap();
        let mut invalid = entry(ProxyKind::Socks5, "invalid.example", 1080, "");
        invalid.name = "Invalid:Name".into();
        assert!(bulk_save_with_entries(vec![endpoint.clone(), invalid]).is_err());
        assert_eq!(load().unwrap().proxies.len(), 1);
        let (saved, _) = bulk_save_with_entries(vec![endpoint]).unwrap();
        assert_eq!(saved[0].name, "[2001:db8::2]:1080");
    }

    #[test]
    fn legacy_credentials_migrate_to_a_protected_disk_entry() {
        let legacy = ProxyDiskEntry {
            id: "proxy-1".into(),
            connection_version: Uuid::nil(),
            name: "proxy".into(),
            kind: ProxyKind::Socks5,
            host: "proxy.example".into(),
            port: 1080,
            username: Some("user".into()),
            password: Some("secret".into()),
            credentials_protected: None,
            credentials_unavailable: false,
            country: "US".into(),
            notes: "note".into(),
        };
        let entry = entry_from_disk(legacy).unwrap();
        let disk = disk_from_entry(&entry, None, false).unwrap();
        let json = serde_json::to_string(&disk).unwrap();

        assert!(!json.contains("secret"));
        assert!(!json.contains("\"username\""));
        assert!(disk.credentials_protected.is_some());
    }

    #[test]
    fn credential_write_policy_preserves_replaces_and_clears_blobs() {
        let existing = ProxyDiskEntry {
            id: "proxy-1".into(),
            connection_version: Uuid::nil(),
            name: "proxy".into(),
            kind: ProxyKind::Http,
            host: "proxy.example".into(),
            port: 8080,
            username: None,
            password: None,
            credentials_protected: Some(protected_data::ProtectedBlob {
                version: 2,
                scheme: "windows-dpapi-current-user".into(),
                blob: "existing-ciphertext".into(),
                sha256: Some("a".repeat(64)),
            }),
            credentials_unavailable: false,
            country: "US".into(),
            notes: "old".into(),
        };
        let mut current = entry(ProxyKind::Http, "proxy.example", 8080, "user");
        current.id = "proxy-1".into();
        current.password = "secret".into();
        current.protected_credentials = existing.credentials_protected.clone();

        let kept = disk_from_entry(&current, Some(&existing), true).unwrap();
        assert_eq!(kept.credentials_protected, existing.credentials_protected);

        current.username = "new-user".into();
        current.password = "new-secret".into();
        current.protected_credentials = None;
        let replaced = disk_from_entry(&current, Some(&existing), false).unwrap();
        assert_ne!(
            replaced.credentials_protected,
            existing.credentials_protected
        );
        assert!(replaced.credentials_protected.is_some());

        current.username.clear();
        current.password.clear();
        let cleared = disk_from_entry(&current, Some(&existing), false).unwrap();
        assert!(cleared.credentials_protected.is_none());
    }

    #[test]
    fn metadata_only_edit_preserves_unavailable_credentials() {
        let protected = protected_data::ProtectedBlob {
            version: 2,
            scheme: "windows-dpapi-current-user".into(),
            blob: "unavailable-ciphertext".into(),
            sha256: Some("b".repeat(64)),
        };
        let entry = ProxyEntry {
            id: "proxy-1".into(),
            connection_version: Uuid::nil(),
            name: "renamed".into(),
            kind: ProxyKind::Https,
            host: "proxy.example".into(),
            port: 443,
            username: String::new(),
            password: String::new(),
            credentials_unavailable: true,
            protected_credentials: Some(protected.clone()),
            country: "US".into(),
            notes: "metadata only".into(),
        };

        let disk = disk_from_entry(&entry, None, true).unwrap();
        assert_eq!(disk.credentials_protected, Some(protected));
        assert!(disk.credentials_unavailable);
    }

    #[test]
    fn inline_proxy_serializer_omits_plaintext_credentials() {
        let mut inline = entry(ProxyKind::Socks5, "proxy.example", 1080, "user");
        inline.password = "secret".into();
        let value = serialize_protected_inline_entry(&inline).unwrap();
        let encoded = serde_json::to_string(&value).unwrap();

        assert!(!encoded.contains("secret"));
        assert!(value.get("credentials_protected").is_some());
    }

    #[test]
    fn backup_v2_proxy_payload_remains_readable() {
        let legacy = serde_json::json!({
            "id": "legacy-proxy",
            "name": "legacy",
            "kind": "http",
            "host": "proxy.example",
            "port": 8080,
            "username": "user",
            "password": "secret",
            "country": "US",
            "notes": ""
        });
        let restored = deserialize_backup_entry(&serde_json::to_vec(&legacy).unwrap(), 2).unwrap();

        assert_eq!(restored.username, "user");
        assert_eq!(restored.password, "secret");
        assert!(!restored.credentials_unavailable);
    }

    #[test]
    fn unavailable_credentials_block_runtime_use() {
        let mut proxy = entry(ProxyKind::Socks5, "proxy.example", 1080, "");
        proxy.credentials_unavailable = true;
        assert_eq!(
            credentials_available(&proxy).unwrap_err().to_string(),
            CREDENTIALS_REENTRY_ERROR
        );
    }

    #[test]
    fn normalization_rejects_invalid_proxy_fields() {
        assert!(normalize_entry(entry(ProxyKind::Socks5, "", 1080, "")).is_err());
        assert!(normalize_entry(entry(ProxyKind::Socks5, "bad host", 1080, "")).is_err());
        assert!(normalize_entry(entry(ProxyKind::Socks5, "127.0.0.1", 0, "")).is_err());

        let mut password_without_user = entry(ProxyKind::Http, "proxy.example", 8080, "");
        password_without_user.password = "secret".to_string();
        assert!(normalize_entry(password_without_user).is_err());
    }

    #[test]
    fn parser_accepts_bracketed_ipv6() {
        let parsed = parse_one_checked("socks5://[2001:db8::1]:1080", &ProxyKind::Socks5)
            .expect("bracketed IPv6 should parse");
        assert_eq!(parsed.host, "[2001:db8::1]");
        assert_eq!(parsed.port, 1080);
    }

    #[test]
    fn preview_reports_invalid_lines_and_removes_duplicates() {
        let existing = vec![entry(ProxyKind::Socks5, "existing.example", 1080, "user")];
        let preview = parse_bulk_against(
            "socks5://user:pass@existing.example:1080\n\
             socks5://user:pass@new.example:1080\n\
             socks5://user:other@NEW.EXAMPLE:1080\n\
             socks4://unsupported.example:1080\n\
             missing-port.example\n\
             new.example:0",
            ProxyKind::Socks5,
            &existing,
        );

        assert_eq!(preview.entries.len(), 1);
        assert_eq!(preview.existing_duplicates, 1);
        assert_eq!(preview.duplicate_lines, 1);
        assert_eq!(preview.invalid.len(), 3);
        assert_eq!(preview.invalid[0].line, 4);
    }

    #[test]
    fn duplicate_key_keeps_distinct_proxy_protocols() {
        let socks = entry(ProxyKind::Socks5, "Proxy.Example.", 1080, "user");
        let http = entry(ProxyKind::Http, "proxy.example", 1080, "user");
        assert_ne!(duplicate_key(&socks), duplicate_key(&http));
    }

    #[test]
    fn bulk_parser_preserves_top_to_bottom_input_order() {
        let preview = parse_bulk_against(
            "192.168.99.7:1081\n192.168.99.7:1082\n192.168.99.7:1083",
            ProxyKind::Socks5,
            &[],
        );
        let parsed_ports: Vec<u16> = preview.entries.iter().map(|proxy| proxy.port).collect();

        assert_eq!(parsed_ports, vec![1081, 1082, 1083]);
    }

    #[test]
    fn unavailable_credentials_do_not_reuse_an_unauthenticated_proxy() {
        let mut store_data = ProxyStore::default();
        let unauthenticated = entry(ProxyKind::Socks5, "proxy.example", 1080, "");
        let (stored, created) = insert_or_reuse_dedup(&mut store_data, unauthenticated).unwrap();
        assert!(created);

        let unavailable = ProxyEntry {
            id: "source-proxy".into(),
            connection_version: Uuid::nil(),
            name: "protected".into(),
            kind: ProxyKind::Socks5,
            host: "proxy.example".into(),
            port: 1080,
            username: String::new(),
            password: String::new(),
            credentials_unavailable: true,
            protected_credentials: Some(protected_data::ProtectedBlob {
                version: 2,
                scheme: "windows-dpapi-current-user".into(),
                blob: "other-user-ciphertext".into(),
                sha256: Some("c".repeat(64)),
            }),
            country: String::new(),
            notes: String::new(),
        };
        let (restored, created) = insert_or_reuse_dedup(&mut store_data, unavailable).unwrap();

        assert!(created);
        assert_ne!(restored.id, stored.id);
        assert!(restored.credentials_unavailable);
        assert_eq!(store_data.proxies.len(), 2);
    }

    #[test]
    fn restored_proxy_dedup_reuses_matching_credentials() {
        let mut store_data = ProxyStore::default();
        let mut first = entry(ProxyKind::Socks5, "Proxy.Example.", 1080, "user");
        first.id = "source-proxy".to_string();
        first.password = "secret".to_string();
        let (stored, created) = insert_or_reuse_dedup(&mut store_data, first).unwrap();
        assert!(created);

        let mut duplicate = entry(ProxyKind::Socks5, "proxy.example", 1080, "user");
        duplicate.id = "other-source-proxy".to_string();
        duplicate.password = "secret".to_string();
        let (reused, created) = insert_or_reuse_dedup(&mut store_data, duplicate).unwrap();

        assert!(!created);
        assert_eq!(reused.id, stored.id);
        assert_eq!(store_data.proxies.len(), 1);
    }

    #[test]
    fn restored_proxy_dedup_rejects_password_conflicts() {
        let mut store_data = ProxyStore::default();
        let mut first = entry(ProxyKind::Http, "proxy.example", 8080, "user");
        first.password = "first".to_string();
        insert_or_reuse_dedup(&mut store_data, first).unwrap();

        let mut conflict = entry(ProxyKind::Http, "PROXY.EXAMPLE.", 8080, "user");
        conflict.password = "second".to_string();
        assert!(insert_or_reuse_dedup(&mut store_data, conflict).is_err());
        assert_eq!(store_data.proxies.len(), 1);
    }

    #[test]
    fn result_from_previous_connection_is_discarded() {
        let _store = crate::store::TestStore::new();
        let saved = upsert_dedup(entry(ProxyKind::Socks5, "127.0.0.1", 1080, "")).unwrap();
        let request = |name: &str, port| ProxySaveRequest {
            id: saved.id.clone(),
            name: name.into(),
            kind: saved.kind.clone(),
            host: saved.host.clone(),
            port,
            country: String::new(),
            notes: String::new(),
            credentials: ProxyCredentialsUpdate::Keep,
        };
        let (renamed, _, _, test) = upsert_with_status(request("Renamed", 1080)).unwrap();
        assert_eq!(renamed.connection_version, saved.connection_version);
        assert!(test.is_none());
        let (changed, _, _, test) = upsert_with_status(request("Renamed", 1081)).unwrap();
        assert_ne!(changed.connection_version, saved.connection_version);
        assert!(test.is_some());
        assert_eq!(
            verify_saved_connection(&saved).unwrap_err().to_string(),
            TEST_CANCELLED_ERROR
        );
        assert!(verify_saved_connection(&changed).is_ok());
    }

    #[test]
    fn geo_provider_order_starts_at_preferred_and_wraps() {
        let mut expected = [
            "ipwho.is",
            "geojs.io",
            "country.is",
            "bigdatacloud.com",
            "freeipapi.com",
        ];
        for preferred in expected {
            assert_eq!(normalize_geo_provider(preferred), preferred);
            assert_eq!(geo_provider_order(preferred), expected);
            expected.rotate_left(1);
        }
    }

    #[test]
    fn unknown_geo_provider_uses_default_order() {
        assert_eq!(DEFAULT_GEO_PROVIDER, "ipwho.is");
        for provider in ["ipapi.is", "", "removed.example"] {
            assert_eq!(normalize_geo_provider(provider), DEFAULT_GEO_PROVIDER);
            assert_eq!(geo_provider_order(provider), GEO_PROVIDERS);
        }
    }

    #[test]
    fn parse_geo_provider_responses_cover_all_supported_providers() {
        use serde_json::json;

        let ip = "203.0.113.7";
        let client = json!({"ipString": ip});
        let cases = [
            (
                "ipwho.is",
                "country_code",
                json!({
                    "success": true, "ip": ip, "country": "Japan", "country_code": " jp ",
                    "region": "Kanto", "city": "Tokyo", "connection": {"isp": "Example"},
                    "timezone": {"id": "Asia/Tokyo"}, "latitude": 35.5, "longitude": 139.75
                }),
            ),
            (
                "geojs.io",
                "country_code",
                json!({
                    "ip": ip, "country": "Japan", "country_code": "jP", "region": "Kanto",
                    "city": "Tokyo", "organization": "Example", "timezone": "Asia/Tokyo",
                    "latitude": "35.5", "longitude": "139.75", "accuracy": "2.5"
                }),
            ),
            (
                "country.is",
                "country",
                json!({
                    "ip": ip, "country": " jp\t", "subdivision": "Kanto", "city": "Tokyo",
                    "asn": {"organization": "Example"}, "location": {"time_zone": "Asia/Tokyo",
                        "latitude": "35.5", "longitude": "139.75", "accuracy_radius": 2.5}
                }),
            ),
            (
                "bigdatacloud.com",
                "countryCode",
                json!({
                    "countryName": "Japan", "countryCode": "Jp", "principalSubdivision": "Kanto",
                    "city": "Tokyo", "latitude": 35.5, "longitude": 139.75,
                    "localityInfo": {"informative": [{"description": "Time Zone", "name": "Asia/Tokyo"}]}
                }),
            ),
            (
                "freeipapi.com",
                "countryCode",
                json!({
                    "ipAddress": ip, "countryName": "Japan", "countryCode": " jp ",
                    "regionName": "Kanto", "cityName": "Tokyo", "asnOrganization": "Example",
                    "timeZones": ["Asia/Tokyo"], "latitude": 35.5, "longitude": 139.75
                }),
            ),
        ];
        for (provider, code_key, mut body) in cases {
            let client_info = (provider == "bigdatacloud.com").then_some(&client);
            let info = parse_geo_provider_response(provider, &body, client_info).unwrap();
            assert_eq!(info.provider, provider);
            assert_eq!(info.ip, ip);
            assert_eq!(info.country_code, "JP");
            assert_eq!(
                info.country,
                if provider == "country.is" {
                    "JP"
                } else {
                    "Japan"
                }
            );
            assert_eq!(info.region, "Kanto");
            assert_eq!(info.city, "Tokyo");
            assert_eq!(info.isp, if client_info.is_some() { "" } else { "Example" });
            assert_eq!(info.timezone, "Asia/Tokyo");
            assert_eq!(info.latitude.zip(info.longitude), Some((35.5, 139.75)));
            assert_eq!(
                info.accuracy_meters,
                matches!(provider, "geojs.io" | "country.is").then_some(2500.0)
            );
            assert!(consider_geo_result(&mut None, info).unwrap());

            let empty = parse_geo_provider_response(provider, &json!({}), None).unwrap();
            assert!(empty.ip.is_empty() && empty.country_code.is_empty());
            assert!(empty.city.is_empty() && empty.timezone.is_empty());
            assert!(empty.latitude.is_none() && empty.longitude.is_none());
            assert!(consider_geo_result(&mut None, empty).is_err());

            for code in ["", "J", "JPN", "J1", "-+", "é", "日本"] {
                body[code_key] = json!(code);
                let partial = parse_geo_provider_response(provider, &body, client_info).unwrap();
                assert!(partial.country_code.is_empty());
                assert_eq!(partial.country.is_empty(), provider == "country.is");
                assert_eq!(partial.ip, ip);
                assert_eq!(partial.city, "Tokyo");
                assert_eq!(partial.timezone, "Asia/Tokyo");
                assert!(!consider_geo_result(&mut None, partial).unwrap());
            }
            let location = if provider == "country.is" {
                &mut body["location"]
            } else {
                &mut body
            };
            location["latitude"] = json!("-90.01");
            location["longitude"] = json!(180.01);
            let invalid = parse_geo_provider_response(provider, &body, client_info).unwrap();
            assert!(invalid.latitude.is_none() && invalid.longitude.is_none());
        }

        let error = parse_geo_provider_response(
            "ipwho.is",
            &json!({"success": false, "message": "invalid IP"}),
            None,
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "ipwho.is: invalid IP");
        for zones in [json!(["Asia/Tokyo", "Asia/Seoul"]), json!([]), json!(null)] {
            let body = json!({"ipAddress": ip, "timeZones": zones});
            let info = parse_geo_provider_response("freeipapi.com", &body, None).unwrap();
            assert_eq!(info.ip, ip);
            assert!(info.timezone.is_empty());
        }
        let body = json!({
            "locality": "Tokyo", "countryCode": "jp", "latitude": -90, "longitude": "180",
            "localityInfo": {"informative": [{"description": "timezone", "isoName": "Asia/Tokyo"}]}
        });
        let info = parse_geo_provider_response("bigdatacloud.com", &body, None).unwrap();
        assert!(info.ip.is_empty());
        assert_eq!(info.city, "Tokyo");
        assert_eq!(info.timezone, "Asia/Tokyo");
        assert_eq!(info.latitude.zip(info.longitude), Some((-90.0, 180.0)));
        assert!(consider_geo_result(&mut None, info).is_err());
    }
}

// ---- UDP probe (SOCKS5 UDP_ASSOCIATE; RFC 1928 §7) ----

const STUN_TARGETS: [(&str, u16); 3] = [
    ("stun.l.google.com", 19302),
    ("stun1.l.google.com", 19302),
    ("stun.cloudflare.com", 3478),
];
const STUN_BINDING_REQUEST: [u8; 2] = [0x00, 0x01];
const STUN_BINDING_SUCCESS_RESPONSE: [u8; 2] = [0x01, 0x01];
const STUN_MAGIC_COOKIE: [u8; 4] = [0x21, 0x12, 0xA4, 0x42];
const UDP_PROBE_STAGGER_INTERVAL: std::time::Duration = std::time::Duration::from_millis(1_500);

fn build_socks5_udp_stun_packet(host: &str, port: u16, txid: &[u8; 12]) -> Result<Vec<u8>> {
    let host_bytes = host.as_bytes();
    anyhow::ensure!(
        !host_bytes.is_empty() && host_bytes.len() <= u8::MAX as usize,
        "invalid STUN target host length"
    );
    let mut pkt = Vec::with_capacity(7 + host_bytes.len() + 20);
    // SOCKS5 UDP header: RSV(2)=0, FRAG=0, ATYP=DOMAIN(0x03), LEN, HOST, PORT.
    // Sending the domain name avoids any host-side DNS lookup for the probe target.
    pkt.extend_from_slice(&[0x00, 0x00, 0x00, 0x03, host_bytes.len() as u8]);
    pkt.extend_from_slice(host_bytes);
    pkt.extend_from_slice(&port.to_be_bytes());
    // STUN Binding Request (RFC 5389): type=0x0001, length=0, magic cookie, 12-byte txid.
    pkt.extend_from_slice(&STUN_BINDING_REQUEST);
    pkt.extend_from_slice(&[0x00, 0x00]);
    pkt.extend_from_slice(&STUN_MAGIC_COOKIE);
    pkt.extend_from_slice(txid);
    Ok(pkt)
}

const STUN_ATTR_MAPPED_ADDRESS: u16 = 0x0001;
const STUN_ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;

fn has_valid_stun_mapped_address(attrs: &[u8]) -> bool {
    let mut offset = 0usize;
    let mut found_mapped = false;
    while offset < attrs.len() {
        if attrs.len() - offset < 4 {
            return false;
        }
        let attr_type = u16::from_be_bytes([attrs[offset], attrs[offset + 1]]);
        let attr_len = usize::from(u16::from_be_bytes([attrs[offset + 2], attrs[offset + 3]]));
        let value_start = offset + 4;
        let Some(value_end) = value_start.checked_add(attr_len) else {
            return false;
        };
        if value_end > attrs.len() {
            return false;
        }
        let value = &attrs[value_start..value_end];
        if matches!(
            attr_type,
            STUN_ATTR_XOR_MAPPED_ADDRESS | STUN_ATTR_MAPPED_ADDRESS
        ) {
            let valid_addr = match value.get(1) {
                Some(0x01) => value.len() == 8,
                Some(0x02) => value.len() == 20,
                _ => false,
            };
            if !valid_addr {
                return false;
            }
            found_mapped = true;
        }
        let padded_len = (attr_len + 3) & !3;
        let Some(next) = value_start.checked_add(padded_len) else {
            return false;
        };
        if next > attrs.len() {
            return false;
        }
        offset = next;
    }
    found_mapped
}

fn validate_socks5_udp_stun_reply(packet: &[u8], expected_txid: &[u8; 12]) -> bool {
    if packet.len() < 4 || packet[0] != 0 || packet[1] != 0 || packet[2] != 0 {
        return false;
    }
    let header_len = match packet[3] {
        0x01 => 4 + 4 + 2,
        0x04 => 4 + 16 + 2,
        0x03 => {
            let Some(&domain_len) = packet.get(4) else {
                return false;
            };
            5 + usize::from(domain_len) + 2
        }
        _ => return false,
    };
    let Some(payload) = packet.get(header_len..) else {
        return false;
    };
    if payload.len() < 20 {
        return false;
    }
    let declared_len = usize::from(u16::from_be_bytes([payload[2], payload[3]]));
    if declared_len % 4 != 0 || payload.len() != 20 + declared_len {
        return false;
    }
    payload[0..2] == STUN_BINDING_SUCCESS_RESPONSE
        && payload[4..8] == STUN_MAGIC_COOKIE
        && payload[8..20] == expected_txid[..]
        && has_valid_stun_mapped_address(&payload[20..])
}

pub async fn probe_udp(entry: &ProxyEntry) -> Result<u128> {
    credentials_available(entry)?;
    probe_udp_until(entry, tokio::time::Instant::now() + PROXY_TEST_TIMEOUT).await
}

async fn probe_udp_until(entry: &ProxyEntry, deadline: tokio::time::Instant) -> Result<u128> {
    probe_udp_with_targets_until(entry, &STUN_TARGETS, UDP_PROBE_STAGGER_INTERVAL, deadline).await
}

#[derive(Debug)]
enum UdpProbeError {
    Protocol(anyhow::Error),
    Transport(anyhow::Error),
    Target {
        error: anyhow::Error,
        unexpected_payload: bool,
    },
}

fn serial_cutover_delay(
    stagger: std::time::Duration,
    remaining_budget: std::time::Duration,
    remaining_targets: usize,
) -> std::time::Duration {
    stagger.min(remaining_budget / (remaining_targets as u32 + 1))
}

async fn probe_udp_with_targets_until(
    entry: &ProxyEntry,
    targets: &[(&'static str, u16)],
    stagger_interval: std::time::Duration,
    overall_deadline: tokio::time::Instant,
) -> Result<u128> {
    use tokio::time::{sleep_until, Instant};

    if !matches!(entry.kind, ProxyKind::Socks5) {
        anyhow::bail!("UDP probe only supported for SOCKS5");
    }
    anyhow::ensure!(!targets.is_empty(), "no STUN targets configured");
    let started = Instant::now();
    let mut next_start = started;
    let mut targets = targets.iter();
    let mut tasks = tokio::task::JoinSet::new();
    let mut last_error = None;
    let mut unexpected = None;
    let mut concurrent_allowed = true;
    let mut has_associated = false;
    let mut cutover: Option<Instant> = None;

    // Some relays pin an association to its first destination. Stagger new
    // associations without cutting short the receive window of earlier ones.
    loop {
        let now = Instant::now();
        if let Some(at) = cutover {
            if now >= at {
                cutover = None;
                if !concurrent_allowed && !tasks.is_empty() && !targets.as_slice().is_empty() {
                    tasks.abort_all();
                    while let Some(joined) = tasks.join_next().await {
                        match joined {
                            Ok(Ok(())) => return Ok(started.elapsed().as_millis()),
                            Ok(Err(UdpProbeError::Protocol(error)))
                                if Instant::now() >= overall_deadline =>
                            {
                                last_error = Some(error);
                            }
                            Ok(Err(UdpProbeError::Protocol(error))) => return Err(error),
                            Ok(Err(UdpProbeError::Transport(error))) => {
                                last_error = Some(error);
                            }
                            Ok(Err(UdpProbeError::Target {
                                error,
                                unexpected_payload,
                            })) => {
                                has_associated = true;
                                if unexpected_payload {
                                    unexpected = Some(error);
                                } else {
                                    last_error = Some(error);
                                }
                            }
                            Err(error) if error.is_cancelled() => {}
                            Err(error) => {
                                return Err(
                                    anyhow::Error::new(error).context("UDP probe task failed")
                                )
                            }
                        }
                    }
                    next_start = Instant::now();
                }
            }
        }
        let now = Instant::now();
        let can_start = (concurrent_allowed || tasks.is_empty())
            && !targets.as_slice().is_empty()
            && now.max(next_start) < overall_deadline;
        if can_start && now >= next_start {
            if tasks.is_empty() {
                cutover = None;
            }
            let target = *targets.next().expect("pending STUN target");
            let entry = entry.clone();
            tasks.spawn(
                async move { probe_udp_single_target(&entry, target, overall_deadline).await },
            );
            next_start = now + stagger_interval;
            if !concurrent_allowed && cutover.is_none() && !targets.as_slice().is_empty() {
                let remaining_budget = overall_deadline.saturating_duration_since(now);
                cutover = Some(
                    now + serial_cutover_delay(
                        stagger_interval,
                        remaining_budget,
                        targets.as_slice().len(),
                    ),
                );
            }
            continue;
        }
        if tasks.is_empty() {
            if can_start {
                sleep_until(next_start.min(overall_deadline)).await;
                continue;
            }
            break;
        }
        // Each task enforces the same deadline. Let them report any invalid
        // datagrams at expiry instead of racing them with an outer timeout.
        let cutover_deadline = cutover.unwrap_or(overall_deadline);
        let result = tokio::select! {
            biased;
            result = tasks.join_next() => result,
            _ = sleep_until(next_start), if can_start => continue,
            _ = sleep_until(cutover_deadline), if cutover.is_some() => continue,
        };
        let Some(result) = result else {
            continue;
        };
        let result = match result {
            Ok(result) => result,
            Err(error) if error.is_cancelled() => continue,
            Err(error) => return Err(anyhow::Error::new(error).context("UDP probe task failed")),
        };
        match result {
            Ok(()) => {
                tasks.abort_all();
                return Ok(started.elapsed().as_millis());
            }
            Err(UdpProbeError::Protocol(error)) if Instant::now() >= overall_deadline => {
                last_error = Some(error);
            }
            Err(UdpProbeError::Protocol(error)) => {
                tasks.abort_all();
                return Err(error);
            }
            Err(UdpProbeError::Transport(error)) => {
                if tasks.is_empty() && !has_associated {
                    return Err(error);
                }
                if !tasks.is_empty() {
                    // A proxy may limit concurrent connections. Keep active
                    // sessions and continue with one connection at a time.
                    concurrent_allowed = false;
                    if cutover.is_none() && !targets.as_slice().is_empty() {
                        let now = Instant::now();
                        let remaining_budget = overall_deadline.saturating_duration_since(now);
                        cutover = Some(
                            now + serial_cutover_delay(
                                stagger_interval,
                                remaining_budget,
                                targets.as_slice().len(),
                            ),
                        );
                    }
                } else if !concurrent_allowed {
                    next_start = Instant::now();
                }
                last_error = Some(error);
            }
            Err(UdpProbeError::Target {
                error,
                unexpected_payload,
            }) => {
                has_associated = true;
                if unexpected_payload {
                    unexpected = Some(error);
                } else {
                    last_error = Some(error);
                }
                next_start = Instant::now();
            }
        }
        if tasks.is_empty() {
            cutover = None;
        }
    }
    Err(unexpected
        .or(last_error)
        .unwrap_or_else(|| anyhow::anyhow!(PROXY_TEST_TIMEOUT_ERROR)))
}

async fn open_udp_association(
    entry: &ProxyEntry,
) -> Result<(tokio::net::TcpStream, SocketAddr), UdpProbeError> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let transport = |error: std::io::Error| UdpProbeError::Transport(error.into());
    let mut tcp = tokio::net::TcpStream::connect(endpoint_name(&entry.host, entry.port))
        .await
        .context("connect failed")
        .map_err(UdpProbeError::Transport)?;
    socks5_handshake(&mut tcp, entry)
        .await
        .map_err(|error| match error {
            Socks5HandshakeError::Protocol(error) => UdpProbeError::Protocol(error),
            Socks5HandshakeError::Transport(error) => UdpProbeError::Transport(error),
        })?;
    // UDP_ASSOCIATE: cmd=0x03, ATYP=IPv4, addr=0.0.0.0, port=0
    tcp.write_all(&[0x05, 0x03, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
        .await
        .map_err(transport)?;
    let mut hdr = [0u8; 4];
    tcp.read_exact(&mut hdr).await.map_err(transport)?;
    if hdr[0] != 0x05 {
        return Err(UdpProbeError::Protocol(anyhow::anyhow!("not SOCKS5")));
    }
    if hdr[2] != 0x00 {
        return Err(UdpProbeError::Protocol(anyhow::anyhow!(
            "invalid SOCKS5 UDP_ASSOCIATE reply"
        )));
    }
    if hdr[1] != 0x00 {
        return Err(UdpProbeError::Protocol(anyhow::anyhow!(
            "UDP_ASSOCIATE refused (rep={:#x})",
            hdr[1]
        )));
    }
    let ip = match hdr[3] {
        0x01 => {
            let mut ip = [0u8; 4];
            tcp.read_exact(&mut ip).await.map_err(transport)?;
            IpAddr::from(ip)
        }
        0x04 => {
            let mut ip = [0u8; 16];
            tcp.read_exact(&mut ip).await.map_err(transport)?;
            IpAddr::from(ip)
        }
        _ => {
            return Err(UdpProbeError::Protocol(anyhow::anyhow!(
                "unsupported ATYP in UDP reply"
            )))
        }
    };
    let port = tcp.read_u16().await.map_err(transport)?;
    let relay =
        resolve_udp_relay(SocketAddr::new(ip, port), || tcp.peer_addr()).map_err(transport)?;
    Ok((tcp, relay))
}

fn resolve_udp_relay(
    mut relay: SocketAddr,
    tcp_peer: impl FnOnce() -> std::io::Result<SocketAddr>,
) -> std::io::Result<SocketAddr> {
    let port = relay.port();
    if relay.ip().is_unspecified() {
        relay = tcp_peer()?;
        relay.set_port(port);
    }
    if let IpAddr::V6(ipv6) = relay.ip() {
        if let Some(ipv4) = ipv6.to_ipv4_mapped() {
            relay = SocketAddr::new(ipv4.into(), port);
        }
    }
    Ok(relay)
}

async fn probe_udp_single_target(
    entry: &ProxyEntry,
    (host, port): (&str, u16),
    overall_deadline: tokio::time::Instant,
) -> Result<(), UdpProbeError> {
    use tokio::time::timeout_at;

    // RFC 1928: keep the TCP control stream alive for the entire exchange.
    let (_control, relay) = match timeout_at(overall_deadline, open_udp_association(entry)).await {
        Ok(result) => result?,
        Err(error) => {
            return Err(UdpProbeError::Transport(
                anyhow::Error::new(error).context(PROXY_TEST_TIMEOUT_ERROR),
            ))
        }
    };
    let mut unexpected_payload = false;
    let exchange = async {
        let local = if relay.is_ipv6() {
            "[::]:0"
        } else {
            "0.0.0.0:0"
        };
        let udp = tokio::net::UdpSocket::bind(local)
            .await
            .context("UDP bind failed")?;
        udp.connect(relay)
            .await
            .context("UDP relay connect failed")?;
        let mut txid = [0u8; 12];
        txid.copy_from_slice(&Uuid::new_v4().as_bytes()[..12]);
        let pkt = build_socks5_udp_stun_packet(host, port, &txid)?;
        udp.send(&pkt)
            .await
            .with_context(|| format!("UDP send failed for {host}:{port}"))?;

        let mut buf = [0u8; 1500];
        loop {
            let n = udp
                .recv(&mut buf)
                .await
                .with_context(|| format!("UDP recv failed for {host}:{port}"))?;
            if validate_socks5_udp_stun_reply(&buf[..n], &txid) {
                return Ok(());
            }
            unexpected_payload = true;
        }
    };
    timeout_at(overall_deadline, exchange)
        .await
        .with_context(|| format!("STUN probe timed out for {host}:{port}"))
        .and_then(|result| result)
        .map_err(|error| UdpProbeError::Target {
            error: if unexpected_payload {
                error.context(format!("unexpected UDP payload from {host}:{port}"))
            } else {
                error
            },
            unexpected_payload,
        })
}

// ---- Geo lookup ----

#[derive(Debug, Clone, Serialize)]
pub struct GeoInfo {
    pub ip: String,
    pub country: String,
    /// ISO 3166-1 alpha-2.
    pub country_code: String,
    pub region: String,
    pub city: String,
    pub isp: String,
    pub timezone: String,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accuracy_meters: Option<f64>,
    pub provider: String,
}

/// Probe IP/country the world sees when traffic exits the proxy.
pub async fn geo_check(entry: &ProxyEntry, provider_override: Option<String>) -> Result<GeoInfo> {
    credentials_available(entry)?;
    geo_check_via(Some(entry), provider_override).await
}

pub const GEO_PROVIDERS: [&str; 5] = [
    "ipwho.is",
    "geojs.io",
    "country.is",
    "bigdatacloud.com",
    "freeipapi.com",
];
pub const DEFAULT_GEO_PROVIDER: &str = GEO_PROVIDERS[0];

pub fn normalize_geo_provider(provider: &str) -> &'static str {
    GEO_PROVIDERS
        .iter()
        .copied()
        .find(|candidate| *candidate == provider)
        .unwrap_or(DEFAULT_GEO_PROVIDER)
}

/// Return every provider once, starting at the preferred provider and wrapping
/// around the Settings order.
fn geo_provider_order(preferred: &str) -> Vec<&'static str> {
    let preferred = normalize_geo_provider(preferred);
    let start = GEO_PROVIDERS
        .iter()
        .position(|provider| *provider == preferred)
        .unwrap_or(0);
    GEO_PROVIDERS
        .iter()
        .cycle()
        .skip(start)
        .take(GEO_PROVIDERS.len())
        .copied()
        .collect()
}

// Keep country and timezone usable before preferring city-level detail. Region
// is optional: city-states and some providers legitimately omit it.
fn geo_detail_level(
    country_code: &str,
    timezone: &str,
    latitude: Option<f64>,
    longitude: Option<f64>,
    city: &str,
) -> (bool, bool, bool, bool) {
    (
        !country_code.trim().is_empty(),
        !timezone.trim().is_empty(),
        latitude.is_some() && longitude.is_some(),
        !city.trim().is_empty(),
    )
}

fn consider_geo_result(best: &mut Option<GeoInfo>, info: GeoInfo) -> Result<bool> {
    let ip = info
        .ip
        .parse::<std::net::IpAddr>()
        .context("geo response has no valid IP")?;
    if let Some(current) = best.as_ref() {
        if current.ip.parse::<std::net::IpAddr>()? != ip {
            anyhow::bail!(
                "geo response exit IP changed from {} to {}",
                current.ip,
                info.ip
            );
        }
    }
    let detail = geo_detail_level(
        &info.country_code,
        &info.timezone,
        info.latitude,
        info.longitude,
        &info.city,
    );
    if best.as_ref().is_none_or(|current| {
        detail
            > geo_detail_level(
                &current.country_code,
                &current.timezone,
                current.latitude,
                current.longitude,
                &current.city,
            )
    }) {
        *best = Some(info);
    }
    Ok(detail == (true, true, true, true))
}

/// Probe through the selected route within five seconds. Try the preferred
/// provider first; on failure or incomplete geo, race the remaining providers.
/// Keep one provider's whole result for the same exit IP, including timezone
/// and coordinates. At the deadline retain the best valid partial result.
pub async fn geo_check_via(
    entry: Option<&ProxyEntry>,
    provider_override: Option<String>,
) -> Result<GeoInfo> {
    let deadline = tokio::time::Instant::now() + PROXY_TEST_TIMEOUT;
    geo_check_via_until(entry, provider_override, deadline).await
}

async fn geo_check_via_until(
    entry: Option<&ProxyEntry>,
    provider_override: Option<String>,
    deadline: tokio::time::Instant,
) -> Result<GeoInfo> {
    let requested_provider = provider_override
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            settings::load()
                .ok()
                .and_then(|s| s.geo_checker)
                .unwrap_or_else(|| DEFAULT_GEO_PROVIDER.into())
        });
    let entry = entry.cloned();
    lookup_geo(
        geo_provider_order(&requested_provider),
        deadline,
        PREFERRED_GEO_HEAD_START,
        move |provider| {
            let entry = entry.clone();
            async move { geo_check_provider(entry.as_ref(), provider).await }
        },
    )
    .await
}

async fn lookup_geo<F>(
    providers: Vec<&'static str>,
    deadline: tokio::time::Instant,
    head_start: std::time::Duration,
    mut query: impl FnMut(&'static str) -> F,
) -> Result<GeoInfo>
where
    F: std::future::Future<Output = Result<GeoInfo>> + Send + 'static,
{
    let mut providers = providers.into_iter();
    let preferred = providers.next().context("no geolocation providers")?;
    let mut errors = Vec::new();
    let mut best = None;
    let mut tasks = tokio::task::JoinSet::new();
    let request = query(preferred);
    tasks.spawn(async move { (preferred, request.await) });

    let preferred_deadline = deadline.min(tokio::time::Instant::now() + head_start);
    if let Ok(Some(result)) = tokio::time::timeout_at(preferred_deadline, tasks.join_next()).await {
        let (_, result) = result?;
        match result.and_then(|info| consider_geo_result(&mut best, info)) {
            Ok(true) => return Ok(best.expect("complete geo result")),
            Ok(false) => {}
            Err(error) => errors.push(format!("{preferred}: {error}")),
        }
    }

    if tokio::time::Instant::now() < deadline {
        for provider in providers {
            let request = query(provider);
            tasks.spawn(async move { (provider, request.await) });
        }
    }

    while !tasks.is_empty() {
        match tokio::time::timeout_at(deadline, tasks.join_next()).await {
            Ok(Some(result)) => {
                let (provider, result) = result?;
                match result.and_then(|info| consider_geo_result(&mut best, info)) {
                    Ok(true) => break,
                    Ok(false) => {}
                    Err(error) => errors.push(format!("{provider}: {error}")),
                }
            }
            Ok(None) => break,
            Err(_) => {
                errors.push(PROXY_TEST_TIMEOUT_ERROR.to_string());
                break;
            }
        }
    }
    best.ok_or_else(|| {
        anyhow::anyhow!(
            "geo lookup failed after starting with {preferred}: {}",
            errors.join("; ")
        )
    })
}

/// Build an HTTP client routed through `entry`, or direct (system proxy
/// bypassed) when `entry` is None.
fn http_client_via(entry: Option<&ProxyEntry>) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .user_agent(concat!("ShardX Launcher/", env!("CARGO_PKG_VERSION")))
        .timeout(PROXY_TEST_TIMEOUT);
    if let Some(entry) = entry {
        let scheme = match entry.kind {
            ProxyKind::Socks5 => "socks5h", // DNS via proxy
            ProxyKind::Http => "http",
            ProxyKind::Https => "https",
        };
        let proxy_url = if entry.username.is_empty() && entry.password.is_empty() {
            format!("{scheme}://{}:{}", entry.host, entry.port)
        } else {
            let user =
                url::form_urlencoded::byte_serialize(entry.username.as_bytes()).collect::<String>();
            let pass =
                url::form_urlencoded::byte_serialize(entry.password.as_bytes()).collect::<String>();
            format!("{scheme}://{user}:{pass}@{}:{}", entry.host, entry.port)
        };
        let proxy = reqwest::Proxy::all(&proxy_url).context("bad proxy URL")?;
        builder = builder.proxy(proxy);
    } else {
        // Direct check: bypass any system proxy.
        builder = builder.no_proxy();
    }
    Ok(builder.build()?)
}

/// Probe whether the proxy exit path is alive at all, using neutral targets
/// deliberately unrelated to the geo providers. A geo lookup through the proxy
/// can fail while the exit works fine (provider outage, rate limit, or a site
/// blocked from the exit region); a success here isolates the failure to the
/// geo lookup instead of the proxy chain.
pub async fn exit_liveness(entry: &ProxyEntry) -> Result<()> {
    const TARGETS: [&str; 2] = [
        "https://www.cloudflare.com/cdn-cgi/trace",
        "http://www.msftconnecttest.com/connecttest.txt",
    ];
    let client = http_client_via(Some(entry))?;
    // One successful target is sufficient; cancel the other request immediately.
    let mut tasks = tokio::task::JoinSet::new();
    for target in TARGETS {
        let client = client.clone();
        tasks.spawn(async move { (target, client.get(target).send().await) });
    }
    let mut errors = Vec::new();
    while let Some(result) = tasks.join_next().await {
        let (target, response) = result?;
        match response {
            Ok(response) => {
                if response.status().is_success() {
                    return Ok(());
                }
                errors.push(format!("{target}: HTTP {}", response.status()));
            }
            Err(error) => errors.push(format!("{target}: {error}")),
        }
    }
    anyhow::bail!("exit liveness probes failed: {}", errors.join("; "))
}

#[derive(Debug)]
pub struct LaunchProxyCheck {
    pub geo: Result<GeoInfo>,
    pub udp_ok: bool,
}

/// All network checks for one launch share a single five-second deadline.
/// Geo success proves exit liveness; otherwise a neutral target must succeed.
/// UDP is optional and cannot delay reporting a failed exit.
pub async fn check_for_launch(entry: &ProxyEntry, need_udp: bool) -> Result<LaunchProxyCheck> {
    credentials_available(entry)?;
    let deadline = tokio::time::Instant::now() + PROXY_TEST_TIMEOUT;
    let endpoint = format!("{}:{}", entry.host, entry.port);
    let connection = tokio::time::timeout_at(deadline, tokio::net::TcpStream::connect(&endpoint))
        .await
        .context(PROXY_TEST_TIMEOUT_ERROR)
        .and_then(|result| result.map_err(anyhow::Error::from))
        .with_context(|| format!("Cannot connect to proxy {endpoint}; browser launch cancelled. Check the proxy and try again."))?;
    drop(connection);

    let geo = geo_check_via_until(Some(entry), None, deadline);
    let exit = exit_liveness(entry);
    let udp = probe_udp_until(entry, deadline);
    tokio::pin!(geo, exit, udp);
    let mut geo_result = None;
    let mut exit_result = None;
    let mut udp_ok = (!(need_udp && matches!(entry.kind, ProxyKind::Socks5))).then_some(false);
    loop {
        if let (Some(Err(_)), Some(Err(error))) = (&geo_result, &exit_result) {
            anyhow::bail!(
                "Proxy {endpoint} exit check failed; browser launch cancelled. Check the proxy/upstream and try again. ({error:#})"
            );
        }
        let exit_verified =
            matches!(&geo_result, Some(Ok(_))) || matches!(&exit_result, Some(Ok(())));
        if let (true, Some(udp_ok)) = (exit_verified, udp_ok) {
            if let Some(geo) = geo_result.take() {
                return Ok(LaunchProxyCheck { geo, udp_ok });
            }
        }
        tokio::select! {
            biased;
            result = &mut geo, if geo_result.is_none() => geo_result = Some(result),
            result = &mut exit, if exit_result.is_none() && !matches!(&geo_result, Some(Ok(_))) => exit_result = Some(result),
            result = &mut udp, if udp_ok.is_none() => udp_ok = Some(result.is_ok()),
            _ = tokio::time::sleep_until(deadline) => {
                geo_result.get_or_insert_with(|| Err(anyhow::anyhow!(PROXY_TEST_TIMEOUT_ERROR)));
                exit_result.get_or_insert_with(|| Err(anyhow::anyhow!(PROXY_TEST_TIMEOUT_ERROR)));
                udp_ok.get_or_insert(false);
            }
        }
    }
}

async fn geo_check_provider(entry: Option<&ProxyEntry>, provider: &str) -> Result<GeoInfo> {
    let url = match provider {
        "ipwho.is" => "https://ipwho.is/",
        "geojs.io" => "https://get.geojs.io/v1/ip/geo.json",
        "country.is" => "https://api.country.is/?fields=city,subdivision,location,asn",
        "bigdatacloud.com" => {
            "https://api.bigdatacloud.net/data/reverse-geocode-client?localityLanguage=en"
        }
        "freeipapi.com" => "https://free.freeipapi.com/api/v1/json",
        _ => unreachable!("provider is normalized above"),
    };

    let client = http_client_via(entry)?;

    let body: serde_json::Value = client
        .get(url)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let client_info: Option<serde_json::Value> = if provider == "bigdatacloud.com" {
        Some(
            client
                .get("https://api.bigdatacloud.net/data/client-info")
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?,
        )
    } else {
        None
    };

    parse_geo_provider_response(provider, &body, client_info.as_ref())
}

fn normalize_country_code(code: &str) -> String {
    let code = code.trim();
    if code.len() == 2 && code.bytes().all(|byte| byte.is_ascii_alphabetic()) {
        code.to_ascii_uppercase()
    } else {
        String::new()
    }
}

fn parse_geo_provider_response(
    provider: &str,
    body: &serde_json::Value,
    client_info: Option<&serde_json::Value>,
) -> Result<GeoInfo> {
    let text = |path: &str| body.pointer(path).and_then(|v| v.as_str()).unwrap_or("");
    let location = if provider == "country.is" {
        &body["location"]
    } else {
        body
    };
    let number = |key: &str| {
        let value = location.get(key)?;
        value.as_f64().or_else(|| value.as_str()?.parse().ok())
    };
    let latitude = number("latitude").filter(|value| (-90.0..=90.0).contains(value));
    let longitude = number("longitude").filter(|value| (-180.0..=180.0).contains(value));
    let accuracy_meters = |key| {
        number(key)
            .filter(|km| km.is_finite() && *km > 0.0)
            .map(|km| km * 1000.0)
    };
    let info = match provider {
        "ipwho.is" => {
            if body.get("success").and_then(|v| v.as_bool()) == Some(false) {
                anyhow::bail!("ipwho.is: {}", text("/message"));
            }
            GeoInfo {
                ip: text("/ip").into(),
                country: text("/country").into(),
                country_code: normalize_country_code(text("/country_code")),
                region: text("/region").into(),
                city: text("/city").into(),
                isp: text("/connection/isp").into(),
                timezone: text("/timezone/id").into(),
                latitude,
                longitude,
                accuracy_meters: None,
                provider: provider.into(),
            }
        }
        "geojs.io" => GeoInfo {
            ip: text("/ip").into(),
            country: text("/country").into(),
            country_code: normalize_country_code(text("/country_code")),
            region: text("/region").into(),
            city: text("/city").into(),
            isp: text("/organization").into(),
            timezone: text("/timezone").into(),
            latitude,
            longitude,
            accuracy_meters: accuracy_meters("accuracy"),
            provider: provider.into(),
        },
        "country.is" => {
            let country_code = normalize_country_code(text("/country"));
            GeoInfo {
                ip: text("/ip").into(),
                country: country_code.clone(),
                country_code,
                region: text("/subdivision").into(),
                city: text("/city").into(),
                isp: text("/asn/organization").into(),
                timezone: text("/location/time_zone").into(),
                latitude,
                longitude,
                accuracy_meters: accuracy_meters("accuracy_radius"),
                provider: provider.into(),
            }
        }
        "bigdatacloud.com" => {
            let timezone = body
                .pointer("/localityInfo/informative")
                .and_then(|v| v.as_array())
                .and_then(|items| {
                    items.iter().find(|item| {
                        item.get("description")
                            .and_then(|v| v.as_str())
                            .map(|description| {
                                description.eq_ignore_ascii_case("time zone")
                                    || description.eq_ignore_ascii_case("timezone")
                            })
                            .unwrap_or(false)
                    })
                })
                .and_then(|item| item.get("name").or_else(|| item.get("isoName")))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let city = {
                let city = text("/city");
                if city.is_empty() {
                    text("/locality")
                } else {
                    city
                }
            };
            GeoInfo {
                ip: client_info
                    .and_then(|v| v.get("ipString"))
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .into(),
                country: text("/countryName").into(),
                country_code: normalize_country_code(text("/countryCode")),
                region: text("/principalSubdivision").into(),
                city: city.into(),
                isp: String::new(),
                timezone,
                latitude,
                longitude,
                accuracy_meters: None,
                provider: provider.into(),
            }
        }
        "freeipapi.com" => {
            // FreeIPAPI returns every timezone used by the country, not an
            // IP-specific zone. Only expose it when the country has one zone.
            let timezone = body
                .get("timeZones")
                .and_then(|v| v.as_array())
                .filter(|zones| zones.len() == 1)
                .and_then(|zones| zones.first())
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            GeoInfo {
                ip: text("/ipAddress").into(),
                country: text("/countryName").into(),
                country_code: normalize_country_code(text("/countryCode")),
                region: text("/regionName").into(),
                city: text("/cityName").into(),
                isp: text("/asnOrganization").into(),
                timezone,
                latitude,
                longitude,
                accuracy_meters: None,
                provider: provider.into(),
            }
        }
        _ => unreachable!("provider is normalized above"),
    };
    Ok(info)
}

/// Map ISO-3166 alpha-2 to BCP-47 locale (coarse).
pub fn country_to_locale(cc: &str) -> &'static str {
    match cc.to_ascii_uppercase().as_str() {
        "US" => "en-US",
        "GB" | "UK" => "en-GB",
        "CA" => "en-CA",
        "AU" => "en-AU",
        "NZ" => "en-NZ",
        "IE" => "en-IE",
        "ZA" => "en-ZA",
        "IN" => "en-IN",
        "DE" => "de-DE",
        "AT" => "de-AT",
        "CH" => "de-CH",
        "FR" => "fr-FR",
        "BE" => "fr-BE",
        "ES" => "es-ES",
        "MX" => "es-MX",
        "AR" => "es-AR",
        "CO" => "es-CO",
        "CL" => "es-CL",
        "IT" => "it-IT",
        "NL" => "nl-NL",
        "PL" => "pl-PL",
        "BR" => "pt-BR",
        "PT" => "pt-PT",
        "RO" => "ro-RO",
        "RU" => "ru-RU",
        "BY" => "be-BY",
        "UA" => "uk-UA",
        "TR" => "tr-TR",
        "GR" => "el-GR",
        "CZ" => "cs-CZ",
        "SK" => "sk-SK",
        "HU" => "hu-HU",
        "SE" => "sv-SE",
        "FI" => "fi-FI",
        "NO" => "nb-NO",
        "DK" => "da-DK",
        "BG" => "bg-BG",
        "HR" => "hr-HR",
        "SI" => "sl-SI",
        "RS" => "sr-RS",
        "IL" => "he-IL",
        "SA" | "AE" | "EG" => "ar-SA",
        "ID" => "id-ID",
        "MY" => "ms-MY",
        "PH" => "fil-PH",
        "VN" => "vi-VN",
        "TH" => "th-TH",
        "CN" => "zh-CN",
        "HK" => "zh-HK",
        "TW" => "zh-TW",
        "JP" => "ja-JP",
        "KR" => "ko-KR",
        _ => "en-US",
    }
}

// ---- Test history ----

/// One observation of a proxy's exit state; same-IP consecutive entries collapse.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestSnapshot {
    pub first_seen: String,
    pub last_seen: String,
    pub ip: String,
    pub country_code: String,
    pub country: String,
    pub region: String,
    pub city: String,
    pub isp: String,
    pub timezone: String,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accuracy_meters: Option<f64>,
    pub tcp_ms: Option<u128>,
    #[serde(default)]
    pub tcp_error: Option<String>,
    pub udp_ms: Option<u128>,
    pub udp_error: Option<String>,
    pub provider: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct HistoryStore {
    #[serde(default)]
    coordinates_are_optional: bool,
    #[serde(default)]
    tests_by_proxy: HashMap<String, ProxyTestHistory>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ProxyTestHistory {
    connection_version: Uuid,
    snapshots: Vec<TestSnapshot>,
}

impl HistoryStore {
    fn snapshots(&self, entry: &ProxyEntry) -> &[TestSnapshot] {
        self.tests_by_proxy
            .get(&entry.id)
            .filter(|history| history.connection_version == entry.connection_version)
            .map_or(&[], |history| history.snapshots.as_slice())
    }
}

fn history_path() -> Result<PathBuf> {
    Ok(store::config_root()?.join("proxies-history.json"))
}

fn load_history_unlocked() -> Result<HistoryStore> {
    let path = history_path()?;
    if !path.exists() {
        return Ok(HistoryStore::default());
    }
    let mut history: HistoryStore = store::load_json_with_backup(&path)?;
    if !history.coordinates_are_optional {
        for entry in history
            .tests_by_proxy
            .values_mut()
            .flat_map(|history| &mut history.snapshots)
        {
            entry.latitude = entry.latitude.filter(|value| *value != 0.0);
            entry.longitude = entry.longitude.filter(|value| *value != 0.0);
        }
    }
    Ok(history)
}

fn save_history(s: &HistoryStore) -> Result<()> {
    let body = serde_json::to_string_pretty(s)?;
    store::atomic_write(&history_path()?, body.as_bytes())
}

fn record_test(entry: &ProxyEntry, snap: TestSnapshot) -> Result<TestSnapshot> {
    let mut store = load_history_unlocked()?;
    store.coordinates_are_optional = true;
    let history = store
        .tests_by_proxy
        .entry(entry.id.clone())
        .or_insert_with(|| ProxyTestHistory {
            connection_version: entry.connection_version,
            snapshots: Vec::new(),
        });
    if history.connection_version != entry.connection_version {
        history.connection_version = entry.connection_version;
        history.snapshots.clear();
    }
    let recorded = update_test_history(&mut history.snapshots, snap);
    save_history(&store)?;
    Ok(recorded)
}

fn update_test_history(entries: &mut Vec<TestSnapshot>, mut snap: TestSnapshot) -> TestSnapshot {
    if let Some(last) = entries.last_mut() {
        if !snap.ip.is_empty() && last.ip == snap.ip {
            if geo_detail_level(
                &snap.country_code,
                &snap.timezone,
                snap.latitude,
                snap.longitude,
                &snap.city,
            ) >= geo_detail_level(
                &last.country_code,
                &last.timezone,
                last.latitude,
                last.longitude,
                &last.city,
            ) {
                snap.first_seen = last.first_seen.clone();
                *last = snap;
            } else {
                // A partial response must not erase known geo for this same IP.
                last.last_seen = snap.last_seen;
                last.tcp_ms = snap.tcp_ms;
                last.tcp_error = snap.tcp_error;
                last.udp_ms = snap.udp_ms;
                last.udp_error = snap.udp_error;
            }
            return last.clone();
        }
    }
    if snap.first_seen.is_empty() {
        snap.first_seen = snap.last_seen.clone();
    }
    entries.push(snap.clone());
    if entries.len() > 50 {
        let drop = entries.len() - 50;
        entries.drain(..drop);
    }
    snap
}

pub fn history(proxy_id: &str) -> Result<Vec<TestSnapshot>> {
    let _guard = PROXY_HISTORY_LOCK
        .read()
        .map_err(|_| anyhow::anyhow!("proxy history lock poisoned"))?;
    let entry = get(proxy_id)?.ok_or_else(|| anyhow::anyhow!(TEST_CANCELLED_ERROR))?;
    Ok(load_history_unlocked()?.snapshots(&entry).to_vec())
}

pub fn catalog() -> Result<Vec<ProxyCatalogEntry>> {
    let (proxies, history) = {
        let _history_guard = PROXY_HISTORY_LOCK
            .read()
            .map_err(|_| anyhow::anyhow!("proxy history lock poisoned"))?;
        (list()?, load_history_unlocked()?)
    };
    Ok(join_catalog(
        crate::display_order::sort_proxies(proxies)?,
        history,
    ))
}

fn join_catalog(proxies: Vec<ProxyEntry>, history: HistoryStore) -> Vec<ProxyCatalogEntry> {
    proxies
        .into_iter()
        .map(|proxy| ProxyCatalogEntry {
            latest_test: history.snapshots(&proxy).last().cloned(),
            metadata: proxy.into(),
        })
        .collect()
}

pub fn launch_geo_fallback(entry: &ProxyEntry, current_ip: &str) -> Option<TestSnapshot> {
    let _guard = PROXY_HISTORY_LOCK.read().ok()?;
    let history = load_history_unlocked().ok()?;
    latest_location_for_exit(history.snapshots(entry), current_ip)
}

fn latest_location_for_exit(entries: &[TestSnapshot], current_ip: &str) -> Option<TestSnapshot> {
    let ip: std::net::IpAddr = current_ip.parse().ok()?;
    entries
        .iter()
        .rev()
        .find(|snapshot| {
            snapshot.ip.parse::<std::net::IpAddr>().ok() == Some(ip)
                && !snapshot.country_code.is_empty()
                && !snapshot.timezone.is_empty()
                && snapshot.latitude.is_some()
                && snapshot.longitude.is_some()
        })
        .cloned()
}

fn unix_now() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let s = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("@{s}")
}

fn verify_saved_connection(entry: &ProxyEntry) -> Result<()> {
    if load_unlocked()?.proxies.iter().any(|saved| {
        saved.id == entry.id
            && saved.connection_version == entry.connection_version
            && same_connection(saved, entry)
    }) {
        Ok(())
    } else {
        anyhow::bail!(TEST_CANCELLED_ERROR)
    }
}

fn persist_test_result(entry: &ProxyEntry, snap: TestSnapshot) -> Result<TestSnapshot> {
    let history_guard = PROXY_HISTORY_LOCK
        .write()
        .map_err(|_| anyhow::anyhow!("proxy history lock poisoned"))?;
    let store_guard = PROXY_STORE_LOCK
        .read()
        .map_err(|_| anyhow::anyhow!("proxy store lock poisoned"))?;
    verify_saved_connection(entry)?;
    let recorded = record_test(entry, snap)?;
    drop(store_guard);
    drop(history_guard);
    crate::notify_store_changed("proxies");
    Ok(recorded)
}

async fn acquire_test_capacity(
    mut manual: watch::Receiver<bool>,
) -> Result<(SemaphorePermit<'static>, Option<SemaphorePermit<'static>>)> {
    let background_limit = BACKGROUND_TEST_LIMIT
        .get_or_init(|| tokio::sync::Semaphore::new(BACKGROUND_TEST_CONCURRENCY));
    let total_limit =
        TEST_CONCURRENCY.get_or_init(|| tokio::sync::Semaphore::new(BULK_TEST_CONCURRENCY));
    if !*manual.borrow_and_update() {
        let background = tokio::select! {
            biased;
            _ = manual.changed() => None,
            permit = background_limit.acquire() => Some(permit?),
        };
        if let Some(background) = background {
            tokio::select! {
                biased;
                _ = manual.changed() => {}
                permit = total_limit.acquire() => return Ok((permit?, Some(background))),
            }
        }
    }
    Ok((total_limit.acquire().await?, None))
}

async fn collect_test_snapshot(entry: &ProxyEntry) -> Result<TestSnapshot> {
    let now = unix_now();
    // Each concurrent probe has a five-second budget. Assemble completed
    // results after those deadlines so a slow optional probe cannot erase geo.
    let udp_probe = async {
        if matches!(entry.kind, ProxyKind::Socks5) {
            Some(probe_udp(entry).await)
        } else {
            None
        }
    };
    let geo_probe = geo_check(entry, None);
    let (tcp_res, udp_res, geo_res) = tokio::join!(probe(entry), udp_probe, geo_probe);

    let (ip, country_code, country, region, city, isp, tz, lat, lng, accuracy_meters, provider) =
        match geo_res {
            Ok(g) => (
                g.ip.clone(),
                g.country_code.clone(),
                g.country.clone(),
                g.region.clone(),
                g.city.clone(),
                g.isp.clone(),
                g.timezone.clone(),
                g.latitude,
                g.longitude,
                g.accuracy_meters,
                g.provider.clone(),
            ),
            _ => (
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                String::new(),
                None,
                None,
                None,
                String::new(),
            ),
        };

    Ok(TestSnapshot {
        first_seen: String::new(),
        last_seen: now.clone(),
        ip,
        country_code,
        country,
        region,
        city,
        isp,
        timezone: tz,
        latitude: lat,
        longitude: lng,
        accuracy_meters,
        tcp_error: tcp_res.as_ref().err().map(|error| error.to_string()),
        tcp_ms: tcp_res.ok(),
        udp_ms: udp_res
            .as_ref()
            .and_then(|result| result.as_ref().ok().copied()),
        udp_error: udp_res
            .as_ref()
            .and_then(|result| result.as_ref().err().map(|error| error.to_string())),
        provider,
    })
}

async fn run_saved_test(
    request: PreparedProxyTest,
    manual: watch::Receiver<bool>,
) -> Result<TestSnapshot> {
    if let Some(snapshot) = request.preview {
        return persist_test_result(&request.entry, snapshot);
    }
    let _permits = acquire_test_capacity(manual).await?;
    {
        let _guard = PROXY_STORE_LOCK
            .read()
            .map_err(|_| anyhow::anyhow!("proxy store lock poisoned"))?;
        verify_saved_connection(&request.entry)?;
    }
    let snapshot = collect_test_snapshot(&request.entry).await?;
    persist_test_result(&request.entry, snapshot)
}

async fn scheduled_test(request: PreparedProxyTest, lane: TestLane) -> Result<TestSnapshot> {
    let key = (request.entry.id.clone(), request.entry.connection_version);
    let jobs = PROXY_TEST_JOBS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut result = {
        let mut active = jobs
            .lock()
            .map_err(|_| anyhow::anyhow!("proxy test queue lock poisoned"))?;
        if let Some(job) = active.get(&key) {
            if matches!(lane, TestLane::Manual) {
                job.manual.send_if_modified(|manual| {
                    if *manual {
                        return false;
                    }
                    *manual = true;
                    true
                });
            }
            job.result.subscribe()
        } else {
            let (manual, priority) = watch::channel(matches!(lane, TestLane::Manual));
            let (result, receiver) = watch::channel(None);
            let job = Arc::new(ProxyTestJob { manual, result });
            active.insert(key.clone(), Arc::clone(&job));
            tokio::spawn(async move {
                let outcome = tokio::spawn(run_saved_test(request, priority))
                    .await
                    .map_err(|error| error.to_string())
                    .and_then(|result| result.map_err(|error| error.to_string()));
                let mut active = jobs.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                job.result.send_replace(Some(outcome));
                active.remove(&key);
            });
            receiver
        }
    };
    let outcome = result.wait_for(Option::is_some).await?;
    outcome
        .as_ref()
        .expect("completed proxy test")
        .clone()
        .map_err(anyhow::Error::msg)
}

pub async fn full_test(id: &str) -> Result<TestSnapshot> {
    let entry = get(id)?.ok_or_else(|| anyhow::anyhow!(TEST_CANCELLED_ERROR))?;
    scheduled_test(
        PreparedProxyTest {
            entry,
            preview: None,
        },
        TestLane::Manual,
    )
    .await
}

pub async fn full_test_background(entry: &ProxyEntry) -> Result<TestSnapshot> {
    scheduled_test(
        PreparedProxyTest {
            entry: entry.clone(),
            preview: None,
        },
        TestLane::Background,
    )
    .await
}

pub async fn full_test_batch_background(requests: Vec<PreparedProxyTest>) {
    futures_util::future::join_all(requests.into_iter().map(|request| async {
        if let Err(error) = scheduled_test(request, TestLane::Background).await {
            if error.to_string() != TEST_CANCELLED_ERROR {
                eprintln!("[launcher] automatic proxy test did not complete: {error}");
            }
        }
    }))
    .await;
}
#[cfg(test)]
mod snapshot_tests {
    use super::{
        consider_geo_result, join_catalog, latest_location_for_exit, lookup_geo,
        update_test_history, GeoInfo, HistoryStore, ProxyEntry, ProxyKind, ProxyTestHistory,
        TestSnapshot, Uuid,
    };

    fn snap(ip: &str, timezone: &str) -> TestSnapshot {
        TestSnapshot {
            first_seen: String::new(),
            last_seen: String::new(),
            ip: ip.into(),
            country_code: "US".into(),
            country: "United States".into(),
            region: String::new(),
            city: String::new(),
            isp: String::new(),
            timezone: timezone.into(),
            latitude: None,
            longitude: None,
            accuracy_meters: None,
            tcp_ms: None,
            tcp_error: None,
            udp_ms: None,
            udp_error: None,
            provider: "test".into(),
        }
    }

    #[test]
    fn catalog_joins_latest_result_by_id_without_replacing_configuration() {
        let proxy = |id: &str| ProxyEntry {
            id: id.into(),
            connection_version: Uuid::nil(),
            name: id.into(),
            kind: ProxyKind::Socks5,
            host: "127.0.0.1".into(),
            port: 1080,
            country: "CN".into(),
            username: "private-user".into(),
            password: "private-password".into(),
            credentials_unavailable: false,
            protected_credentials: None,
            notes: String::new(),
        };
        let success = snap("203.0.113.7", "America/Los_Angeles");
        let history = HistoryStore {
            coordinates_are_optional: true,
            tests_by_proxy: [
                ("other", vec![success.clone()]),
                ("failed", vec![success.clone(), snap("", "")]),
                ("tested", vec![success.clone()]),
                ("old-connection", vec![success]),
            ]
            .into_iter()
            .map(|(id, snapshots)| {
                (
                    id.into(),
                    ProxyTestHistory {
                        connection_version: Uuid::nil(),
                        snapshots,
                    },
                )
            })
            .collect(),
        };
        let mut changed = proxy("old-connection");
        changed.connection_version = Uuid::new_v4();
        let catalog = join_catalog(
            vec![proxy("tested"), proxy("new"), proxy("failed"), changed],
            history,
        );
        let json = serde_json::to_value(catalog).unwrap();
        assert_eq!(json.as_array().unwrap().len(), 4);
        assert_eq!(json[0]["id"], "tested");
        assert_eq!(json[0]["country"], "CN");
        assert_eq!(json[0]["latest_test"]["country_code"], "US");
        assert_eq!(json[0]["latest_test"]["ip"], "203.0.113.7");
        assert_eq!(json[0]["credentials_configured"], true);
        assert!(json[0].get("username").is_none() && json[0].get("password").is_none());
        assert_eq!(json[1]["id"], "new");
        assert!(json[1]["latest_test"].is_null());
        assert_eq!(json[2]["latest_test"]["ip"], "");
        assert!(json[3]["latest_test"].is_null());
    }

    #[tokio::test]
    async fn saved_tests_share_one_result_and_preview_stays_in_memory_until_save() {
        use super::*;
        let test = crate::store::TestStore::new();
        let opened = open_bulk_preview("socks5://127.0.0.1:1", ProxyKind::Socks5).unwrap();
        let proxy = opened.preview.entries.into_iter().next().unwrap();
        let sample = snap("", "");
        {
            let mut sessions = PREVIEW_SESSIONS.get().unwrap().lock().unwrap();
            sessions
                .get_mut(&opened.session)
                .unwrap()
                .entries
                .get_mut(&proxy.id)
                .unwrap()
                .test = Some((std::time::Instant::now(), sample.clone()));
        }
        assert!(!test.root.join("proxies-history.json").exists());
        let (added, mut tests) = bulk_save_with_entries(vec![proxy]).unwrap();
        attach_preview_results(opened.session, &mut tests);
        let prepared = tests.pop().unwrap();
        assert!(prepared.preview.is_some());
        let (background, manual) = tokio::join!(
            scheduled_test(prepared, TestLane::Background),
            full_test(&added[0].id)
        );
        assert_eq!(background.unwrap().last_seen, manual.unwrap().last_seen);
        assert_eq!(history(&added[0].id).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn queued_background_test_can_take_reserved_manual_capacity() {
        use super::*;
        let background_limit = BACKGROUND_TEST_LIMIT
            .get_or_init(|| tokio::sync::Semaphore::new(BACKGROUND_TEST_CONCURRENCY));
        let _background_slots = background_limit
            .acquire_many(BACKGROUND_TEST_CONCURRENCY as u32)
            .await
            .unwrap();
        let (manual, priority) = watch::channel(false);
        let mut waiting = Box::pin(acquire_test_capacity(priority));
        assert!(futures_util::poll!(waiting.as_mut()).is_pending());
        manual.send_replace(true);
        let (_, background) = tokio::time::timeout(std::time::Duration::from_secs(1), waiting)
            .await
            .unwrap()
            .unwrap();
        assert!(background.is_none());
    }

    #[tokio::test]
    async fn slow_preferred_provider_leaves_time_for_fallback() {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
        let fallback = lookup_geo(
            vec!["preferred", "fallback"],
            deadline,
            std::time::Duration::from_millis(10),
            |provider| async move {
                if provider == "preferred" {
                    std::future::pending::<()>().await;
                }
                Ok(GeoInfo {
                    ip: "203.0.113.10".into(),
                    country_code: "US".into(),
                    country: "United States".into(),
                    region: String::new(),
                    city: "Los Angeles".into(),
                    isp: String::new(),
                    timezone: "America/Los_Angeles".into(),
                    latitude: None,
                    longitude: None,
                    accuracy_meters: None,
                    provider: provider.into(),
                })
            },
        )
        .await
        .unwrap();
        assert_eq!(fallback.provider, "fallback");
    }

    #[test]
    fn cached_location_requires_the_current_exit_and_accepts_zero_coordinates() {
        let mut matching = snap("203.0.113.7", "America/Los_Angeles");
        matching.country_code = "US".into();
        matching.latitude = Some(0.0);
        matching.longitude = Some(0.0);
        let mut other_exit = matching.clone();
        other_exit.ip = "203.0.113.9".into();
        let mut incomplete = matching.clone();
        incomplete.latitude = None;
        let entries = [matching, other_exit, incomplete];
        let result = latest_location_for_exit(&entries, "203.0.113.7").unwrap();
        assert_eq!(result.latitude.zip(result.longitude), Some((0.0, 0.0)));
        assert!(latest_location_for_exit(&entries, "203.0.113.8").is_none());
        assert!(latest_location_for_exit(&entries, "").is_none());
    }

    #[test]
    fn missing_city_is_enriched_and_same_ip_history_is_refreshed() {
        let partial = GeoInfo {
            ip: "203.0.113.10".into(),
            country: "United States".into(),
            country_code: "US".into(),
            region: String::new(),
            city: String::new(),
            isp: "HostPapa".into(),
            timezone: "America/Chicago".into(),
            latitude: Some(37.751),
            longitude: Some(-97.822),
            accuracy_meters: None,
            provider: "geojs.io".into(),
        };
        let complete = GeoInfo {
            region: "California".into(),
            city: "Los Angeles".into(),
            timezone: "America/Los_Angeles".into(),
            latitude: Some(34.0522293),
            longitude: Some(-118.2436823),
            provider: "ipwho.is".into(),
            ..partial.clone()
        };
        let mut best = None;
        assert!(!consider_geo_result(&mut best, partial.clone()).unwrap());
        assert!(consider_geo_result(
            &mut best,
            GeoInfo {
                ip: "203.0.113.20".into(),
                ..complete.clone()
            }
        )
        .is_err());
        assert!(consider_geo_result(
            &mut best,
            GeoInfo {
                ip: String::new(),
                ..complete.clone()
            }
        )
        .is_err());
        assert_eq!(best.as_ref().unwrap().provider, "geojs.io");
        assert!(consider_geo_result(&mut best, complete).unwrap());
        let selected = best.unwrap();

        let mut old = snap(&partial.ip, &partial.timezone);
        old.first_seen = "@100".into();
        old.last_seen = "@100".into();
        old.provider = partial.provider;
        let mut entries = vec![old.clone()];
        let mut fresh = snap(&selected.ip, &selected.timezone);
        fresh.last_seen = "@200".into();
        fresh.region = selected.region;
        fresh.city = selected.city;
        fresh.isp = selected.isp;
        fresh.latitude = selected.latitude;
        fresh.longitude = selected.longitude;
        fresh.provider = selected.provider;
        fresh.tcp_ms = Some(120);
        let refreshed = update_test_history(&mut entries, fresh.clone());
        assert_eq!(entries.len(), 1);
        assert_eq!(refreshed.first_seen, "@100");
        assert_eq!(refreshed.last_seen, "@200");
        assert_eq!(refreshed.city, "Los Angeles");
        assert_eq!(refreshed.region, "California");
        assert_eq!(refreshed.timezone, "America/Los_Angeles");
        assert_eq!(refreshed.provider, "ipwho.is");
        assert_eq!(refreshed.latitude, Some(34.0522293));
        assert_eq!(refreshed.longitude, Some(-118.2436823));

        old.last_seen = "@300".into();
        old.tcp_ms = Some(150);
        let retained = update_test_history(&mut entries, old);
        assert_eq!(retained.city, "Los Angeles");
        assert_eq!(retained.timezone, "America/Los_Angeles");
        assert_eq!(retained.provider, "ipwho.is");
        assert_eq!(retained.first_seen, "@100");
        assert_eq!(retained.last_seen, "@300");
        assert_eq!(retained.tcp_ms, Some(150));

        fresh.city = "San Diego".into();
        fresh.last_seen = "@400".into();
        assert_eq!(update_test_history(&mut entries, fresh).city, "San Diego");
        assert_eq!(entries.len(), 1);
        let mut other_ip = snap("203.0.113.7", "America/Chicago");
        other_ip.last_seen = "@500".into();
        assert!(update_test_history(&mut entries, other_ip).city.is_empty());
        assert_eq!(entries.len(), 2);
    }
}

#[cfg(test)]
mod launch_tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream, UdpSocket};
    use tokio::time::{timeout, Duration, Instant};

    #[tokio::test]
    async fn unresponsive_launch_has_one_deadline_and_releases_reservation() {
        let _test = crate::store::TestStore::new();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let mut connections = Vec::new();
            loop {
                connections.push(listener.accept().await.unwrap().0);
            }
        });
        let entry = ProxyEntry {
            id: String::new(),
            connection_version: Uuid::nil(),
            name: "unresponsive proxy".into(),
            kind: ProxyKind::Socks5,
            host: "127.0.0.1".into(),
            port,
            username: String::new(),
            password: String::new(),
            credentials_unavailable: false,
            protected_credentials: None,
            country: String::new(),
            notes: String::new(),
        };
        let tracker = crate::process::Tracker::new();
        let started = std::time::Instant::now();
        let result = async {
            let _reservation = tracker.reserve_launch("timeout-regression")?;
            check_for_launch(&entry, true).await
        }
        .await;
        let elapsed = started.elapsed();
        server.abort();
        let _ = server.await;
        assert!(result.unwrap_err().to_string().contains("launch cancelled"));
        assert!(elapsed >= PROXY_TEST_TIMEOUT);
        assert!(elapsed < PROXY_TEST_TIMEOUT + std::time::Duration::from_secs(1));
        assert!(!tracker.is_profile_active("timeout-regression"));

        // The same port is now closed: do not spend the geo/UDP budgets on it.
        let started = std::time::Instant::now();
        let error = check_for_launch(&entry, true).await.unwrap_err();
        assert!(error.to_string().contains("Cannot connect to proxy"));
        assert!(started.elapsed() < PROXY_TEST_TIMEOUT);
    }

    fn build_mock_stun_reply(txid: &[u8], include_xor_mapped: bool, trailing: &[u8]) -> Vec<u8> {
        let mut attrs = Vec::new();
        if include_xor_mapped {
            // XOR-MAPPED-ADDRESS (0x0020), len=8, reserved=0, family=IPv4(0x01), xport, xaddr.
            attrs.extend_from_slice(&STUN_ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
            attrs.extend_from_slice(&8u16.to_be_bytes());
            attrs.extend_from_slice(&[0x00, 0x01, 0x12, 0x34, 0x21, 0x12, 0xA4, 0x42]);
        }
        let mut reply = vec![0, 0, 0, 0x01, 127, 0, 0, 1];
        reply.extend_from_slice(&19302u16.to_be_bytes());
        reply.extend_from_slice(&STUN_BINDING_SUCCESS_RESPONSE);
        reply.extend_from_slice(&(attrs.len() as u16).to_be_bytes());
        reply.extend_from_slice(&STUN_MAGIC_COOKIE);
        reply.extend_from_slice(txid);
        reply.extend_from_slice(&attrs);
        reply.extend_from_slice(trailing);
        reply
    }

    async fn mock_socks5_proxy(host: &str) -> (ProxyEntry, TcpListener) {
        let listener = TcpListener::bind(endpoint_name(host, 0)).await.unwrap();
        let entry = ProxyEntry {
            id: String::new(),
            connection_version: Uuid::nil(),
            name: "mock-socks5".into(),
            kind: ProxyKind::Socks5,
            host: host.into(),
            port: listener.local_addr().unwrap().port(),
            username: String::new(),
            password: String::new(),
            credentials_unavailable: false,
            protected_credentials: None,
            country: String::new(),
            notes: String::new(),
        };
        (entry, listener)
    }

    async fn accept_greeting(listener: &TcpListener, method: u8) -> TcpStream {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut greeting = [0u8; 3];
        stream.read_exact(&mut greeting).await.unwrap();
        assert_eq!(greeting, [0x05, 0x01, method]);
        stream
    }

    async fn read_associate_request(stream: &mut TcpStream) {
        let mut assoc = [0u8; 10];
        stream.read_exact(&mut assoc).await.unwrap();
        assert_eq!(assoc, [0x05, 0x03, 0x00, 0x01, 0, 0, 0, 0, 0, 0]);
    }

    // Only the first destination on this control connection receives service.
    struct PinnedRelay {
        control: TcpStream,
        udp: UdpSocket,
        peer: SocketAddr,
        txid: [u8; 12],
    }

    impl PinnedRelay {
        async fn accept(listener: &TcpListener, advertised: IpAddr, target: (&str, u16)) -> Self {
            let mut control = accept_greeting(listener, 0).await;
            control.write_all(&[5, 0]).await.unwrap();
            read_associate_request(&mut control).await;
            let udp = UdpSocket::bind((listener.local_addr().unwrap().ip(), 0))
                .await
                .unwrap();
            let mut reply = vec![5, 0, 0];
            match advertised {
                IpAddr::V4(ip) => {
                    reply.push(1);
                    reply.extend_from_slice(&ip.octets());
                }
                IpAddr::V6(ip) => {
                    reply.push(4);
                    reply.extend_from_slice(&ip.octets());
                }
            }
            reply.extend_from_slice(&udp.local_addr().unwrap().port().to_be_bytes());
            control.write_all(&reply).await.unwrap();
            let mut buf = [0u8; 512];
            let (n, peer) = udp.recv_from(&mut buf).await.unwrap();
            let txid = assert_socks5_udp_stun_request(&buf[..n], target.0, target.1);
            Self {
                control,
                udp,
                peer,
                txid,
            }
        }

        async fn send(&self, reply: &[u8]) {
            self.udp.send_to(reply, self.peer).await.unwrap();
        }

        fn expect_open(&self, name: &str) {
            // After UDP_ASSOCIATE the control stream must stay open and idle.
            match self.control.try_read(&mut [0]) {
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                result => {
                    panic!("{name} control stream not open and idle before STUN reply: {result:?}")
                }
            }
        }

        async fn expect_close(mut self) {
            assert_eq!(self.control.read(&mut [0]).await.unwrap(), 0);
        }
    }

    async fn run_mock_probe(
        probe: impl std::future::Future<Output = Result<u128>>,
        server: impl std::future::Future<Output = ()>,
    ) -> Result<u128> {
        timeout(PROXY_TEST_TIMEOUT + Duration::from_secs(2), async {
            tokio::join!(probe, server).0
        })
        .await
        .expect("probe and all control connections must finish")
    }

    fn assert_socks5_udp_stun_request(
        datagram: &[u8],
        expected_host: &str,
        expected_port: u16,
    ) -> [u8; 12] {
        assert_eq!(&datagram[0..4], &[0x00, 0x00, 0x00, 0x03]);
        let domain_len = usize::from(datagram[4]);
        let domain = std::str::from_utf8(&datagram[5..5 + domain_len]).unwrap();
        assert_eq!(domain, expected_host);
        let dst_port = u16::from_be_bytes([datagram[5 + domain_len], datagram[6 + domain_len]]);
        assert_eq!(dst_port, expected_port);
        let stun_req = &datagram[7 + domain_len..];
        assert_eq!(stun_req.len(), 20);
        assert_eq!(&stun_req[0..2], &STUN_BINDING_REQUEST);
        assert_eq!(&stun_req[2..4], &[0x00, 0x00]);
        assert_eq!(&stun_req[4..8], &STUN_MAGIC_COOKIE);
        stun_req[8..20].try_into().unwrap()
    }

    #[tokio::test]
    async fn socks5_udp_probe_rejects_bad_txid_and_malformed_stun_replies() {
        let (entry, listener) = mock_socks5_proxy("127.0.0.1").await;
        let targets = [("first.invalid", 19302), ("silent.invalid", 3478)];
        let server = async {
            let first =
                PinnedRelay::accept(&listener, Ipv4Addr::UNSPECIFIED.into(), targets[0]).await;
            let mut wrong = first.txid;
            wrong[0] ^= 1;
            let extra_tlv = [0x80, 0x22, 0x00, 0x04, b't', b'e', b's', b't'];
            for malformed in [
                build_mock_stun_reply(&wrong, true, &[]),
                build_mock_stun_reply(&first.txid, false, &[]),
                build_mock_stun_reply(&first.txid, true, &extra_tlv),
            ] {
                assert!(!validate_socks5_udp_stun_reply(&malformed, &first.txid));
                first.send(&malformed).await;
            }
            let second =
                PinnedRelay::accept(&listener, Ipv4Addr::LOCALHOST.into(), targets[1]).await;
            tokio::join!(first.expect_close(), second.expect_close());
        };
        let probe = probe_udp_with_targets_until(
            &entry,
            &targets,
            Duration::from_millis(200),
            Instant::now() + Duration::from_secs(2),
        );
        let error = run_mock_probe(probe, server).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "unexpected UDP payload from first.invalid:19302"
        );
    }

    async fn probe_two_pinned_relays(reply_from_first: bool) {
        let (entry, listener) = mock_socks5_proxy("127.0.0.1").await;
        let server = async {
            let mut first =
                PinnedRelay::accept(&listener, Ipv4Addr::UNSPECIFIED.into(), STUN_TARGETS[0]).await;
            // RFC 1928 §6: closing the TCP connection ends its UDP association.
            let second = tokio::select! {
                biased;
                result = first.control.read_u8() => {
                    panic!("first control stream changed before second request: {result:?}");
                }
                relay = PinnedRelay::accept(
                    &listener, Ipv4Addr::LOCALHOST.into(), STUN_TARGETS[1]
                ) => relay,
            };
            assert_ne!(first.peer, second.peer);
            assert_ne!(first.txid, second.txid);
            first.expect_open("first");
            second.expect_open("second");
            let replying = if reply_from_first { &first } else { &second };
            replying
                .send(&build_mock_stun_reply(&replying.txid, true, &[]))
                .await;
            tokio::join!(first.expect_close(), second.expect_close());
        };
        let elapsed = run_mock_probe(probe_udp(&entry), server).await.unwrap();
        assert!(elapsed >= UDP_PROBE_STAGGER_INTERVAL.as_millis());
    }

    #[tokio::test]
    async fn socks5_udp_probe_uses_independent_associations_when_first_target_drops_packets() {
        probe_two_pinned_relays(false).await;
    }

    #[tokio::test]
    async fn socks5_udp_probe_accepts_late_valid_reply_from_earlier_target() {
        probe_two_pinned_relays(true).await;
    }

    #[tokio::test]
    async fn socks5_udp_probe_stops_after_one_refused_association() {
        let (entry, listener) = mock_socks5_proxy("127.0.0.1").await;
        let probe = tokio::spawn(async move { probe_udp(&entry).await });
        timeout(PROXY_TEST_TIMEOUT, async {
            let mut stream = accept_greeting(&listener, 0).await;
            stream.write_all(&[5, 0]).await.unwrap();
            read_associate_request(&mut stream).await;
            stream.write_all(&[5, 7, 0, 1]).await.unwrap();
            tokio::select! {
                biased;
                _ = listener.accept() => panic!("opened another connection after UDP_ASSOCIATE refusal"),
                result = probe => assert_eq!(result.unwrap().unwrap_err().to_string(), "UDP_ASSOCIATE refused (rep=0x7)"),
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn socks5_udp_probe_advances_immediately_on_target_error() {
        let (entry, listener) = mock_socks5_proxy("127.0.0.1").await;
        let targets = [("", 19302), ("valid.invalid", 3478)];
        let server = async {
            let mut first = accept_greeting(&listener, 0).await;
            first.write_all(&[5, 0]).await.unwrap();
            read_associate_request(&mut first).await;
            first
                .write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 1, 1])
                .await
                .unwrap();
            assert_eq!(first.read(&mut [0]).await.unwrap(), 0);
            let second =
                PinnedRelay::accept(&listener, Ipv4Addr::LOCALHOST.into(), targets[1]).await;
            second
                .send(&build_mock_stun_reply(&second.txid, true, &[]))
                .await;
            second.expect_close().await;
        };
        // The stagger would fall outside the budget unless the first error advances it.
        let probe = probe_udp_with_targets_until(
            &entry,
            &targets,
            PROXY_TEST_TIMEOUT,
            Instant::now() + Duration::from_secs(3),
        );
        run_mock_probe(probe, server).await.unwrap();
    }

    #[tokio::test]
    async fn socks5_udp_probe_handles_ipv6_and_unspecified_relays() {
        for ip in [Ipv6Addr::LOCALHOST, Ipv6Addr::UNSPECIFIED] {
            let (entry, listener) = mock_socks5_proxy("[::1]").await;
            let server = async {
                let relay = PinnedRelay::accept(&listener, ip.into(), STUN_TARGETS[0]).await;
                relay
                    .send(&build_mock_stun_reply(&relay.txid, true, &[]))
                    .await;
                relay.expect_close().await;
            };
            run_mock_probe(probe_udp(&entry), server).await.unwrap();
        }
    }

    #[tokio::test]
    async fn socks5_udp_probe_classifies_handshake_and_association_errors() {
        for (greeting, auth_status, expected) in [
            ([4, 0], None, "not SOCKS5"),
            ([5, 0xff], None, "no acceptable auth method"),
            ([5, 2], Some(1), "auth failed"),
            ([5, 2], Some(0), "unsupported ATYP in UDP reply"),
        ] {
            let (mut entry, listener) = mock_socks5_proxy("127.0.0.1").await;
            let method = if auth_status.is_some() { 2 } else { 0 };
            if method == 2 {
                entry.username = "a".into();
                entry.password = "b".into();
            }
            let server = async {
                let mut stream = accept_greeting(&listener, method).await;
                stream.write_all(&greeting).await.unwrap();
                if let Some(status) = auth_status {
                    let mut auth = [0; 5];
                    stream.read_exact(&mut auth).await.unwrap();
                    assert_eq!(auth, [1, 1, b'a', 1, b'b']);
                    stream.write_all(&[1, status]).await.unwrap();
                    if status == 0 {
                        read_associate_request(&mut stream).await;
                        stream.write_all(&[5, 0, 0, 3]).await.unwrap();
                    }
                }
            };
            let probe = probe_udp_single_target(
                &entry,
                STUN_TARGETS[0],
                Instant::now() + PROXY_TEST_TIMEOUT,
            );
            let (result, ()) = timeout(PROXY_TEST_TIMEOUT, async { tokio::join!(probe, server) })
                .await
                .unwrap();
            let Err(UdpProbeError::Protocol(error)) = result else {
                panic!("expected a protocol rejection: {result:?}");
            };
            assert_eq!(error.to_string(), expected);
        }
    }

    #[tokio::test]
    async fn socks5_udp_probe_stops_on_invalid_method_auth_version_or_reserved_byte() {
        for (method, greeting, auth_reply, associate_reply, expected) in [
            (
                0,
                [5, 2],
                None,
                None,
                "SOCKS5 authentication method rejected (method=0x2)",
            ),
            (2, [5, 2], Some([2, 0]), None, "auth failed"),
            (
                0,
                [5, 0],
                None,
                Some([5, 0, 1, 1]),
                "invalid SOCKS5 UDP_ASSOCIATE reply",
            ),
        ] {
            let (mut entry, listener) = mock_socks5_proxy("127.0.0.1").await;
            if method == 2 {
                entry.username = "a".into();
                entry.password = "b".into();
            }
            let targets = &STUN_TARGETS[..3];
            let server = async {
                let mut first = accept_greeting(&listener, method).await;
                first.write_all(&[5, method]).await.unwrap();
                if method == 2 {
                    let mut auth = [0; 5];
                    first.read_exact(&mut auth).await.unwrap();
                    assert_eq!(auth, [1, 1, b'a', 1, b'b']);
                    first.write_all(&[1, 0]).await.unwrap();
                }
                read_associate_request(&mut first).await;
                let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
                let mut ok_reply = vec![5, 0, 0, 1, 127, 0, 0, 1];
                ok_reply.extend_from_slice(&udp.local_addr().unwrap().port().to_be_bytes());
                first.write_all(&ok_reply).await.unwrap();
                let mut buf = [0u8; 512];
                let (size, _) = udp.recv_from(&mut buf).await.unwrap();
                assert_socks5_udp_stun_request(&buf[..size], targets[0].0, targets[0].1);

                let mut second = accept_greeting(&listener, method).await;
                second.write_all(&greeting).await.unwrap();
                if let Some(reply) = auth_reply {
                    let mut auth = [0; 5];
                    second.read_exact(&mut auth).await.unwrap();
                    assert_eq!(auth, [1, 1, b'a', 1, b'b']);
                    second.write_all(&reply).await.unwrap();
                }
                if let Some(reply) = associate_reply {
                    read_associate_request(&mut second).await;
                    second.write_all(&reply).await.unwrap();
                }
                timeout(Duration::from_millis(600), async {
                    assert_eq!(first.read(&mut [0]).await.unwrap(), 0);
                    assert_eq!(second.read(&mut [0]).await.unwrap(), 0);
                })
                .await
                .expect("protocol rejection must close both active associations");
                assert!(timeout(Duration::from_millis(120), listener.accept())
                    .await
                    .is_err());
            };
            let started = Instant::now();
            let error = run_mock_probe(
                probe_udp_with_targets_until(
                    &entry,
                    targets,
                    Duration::from_millis(80),
                    Instant::now() + Duration::from_secs(2),
                ),
                server,
            )
            .await
            .unwrap_err();
            assert!(started.elapsed() < Duration::from_secs(1));
            assert_eq!(error.to_string(), expected);
        }
    }

    #[tokio::test]
    async fn socks5_udp_probe_preserves_io_error_for_truncated_association_replies() {
        for (reply, expected) in [
            (&[5, 0, 0][..], "early eof"),
            (&[5, 0, 0, 1, 127], "early eof"),
            (&[5, 0, 0, 4, 0], "early eof"),
            (&[5, 0, 0, 1, 127, 0, 0, 1, 0], "unexpected end of file"),
        ] {
            let (entry, listener) = mock_socks5_proxy("127.0.0.1").await;
            let server = async {
                let mut stream = accept_greeting(&listener, 0).await;
                stream.write_all(&[5, 0]).await.unwrap();
                read_associate_request(&mut stream).await;
                stream.write_all(reply).await.unwrap();
                stream.shutdown().await.unwrap();
            };
            let error = run_mock_probe(probe_udp(&entry), server).await.unwrap_err();
            assert_eq!(error.to_string(), expected, "reply: {reply:?}");
            assert_eq!(
                error.downcast_ref::<std::io::Error>().unwrap().kind(),
                std::io::ErrorKind::UnexpectedEof
            );
        }
    }

    #[tokio::test]
    async fn socks5_udp_probe_respects_remaining_launch_budget() {
        let (entry, listener) = mock_socks5_proxy("127.0.0.1").await;
        let deadline = Instant::now() + Duration::from_secs(1);
        let server = async {
            let mut stream = accept_greeting(&listener, 0).await;
            tokio::select! {
                _ = listener.accept() => panic!("started a target outside the remaining budget"),
                result = stream.read_u8() => assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::UnexpectedEof),
            }
        };
        let error = timeout(
            Duration::from_secs(3),
            run_mock_probe(probe_udp_until(&entry, deadline), server),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(error.to_string(), PROXY_TEST_TIMEOUT_ERROR);
        assert!(Instant::now() >= deadline);
        assert_eq!(
            probe_udp_until(&entry, deadline)
                .await
                .unwrap_err()
                .to_string(),
            PROXY_TEST_TIMEOUT_ERROR
        );
    }

    #[tokio::test]
    async fn socks5_udp_probe_keeps_first_association_when_second_connection_drops() {
        let (entry, listener) = mock_socks5_proxy("127.0.0.1").await;
        let targets = [
            ("first.invalid", 19302),
            ("second.invalid", 19302),
            ("third.invalid", 3478),
        ];
        let stagger = Duration::from_millis(300);
        let budget = Duration::from_millis(1800);
        let server = async {
            let first =
                PinnedRelay::accept(&listener, Ipv4Addr::UNSPECIFIED.into(), targets[0]).await;
            let second = accept_greeting(&listener, 0).await;
            drop(second);
            assert!(
                timeout(Duration::from_millis(150), listener.accept())
                    .await
                    .is_err(),
                "opened a third connection after the transport failure"
            );
            first.expect_open("first");
            first
                .send(&build_mock_stun_reply(&first.txid, true, &[]))
                .await;
            first.expect_close().await;
        };
        let elapsed = run_mock_probe(
            probe_udp_with_targets_until(&entry, &targets, stagger, Instant::now() + budget),
            server,
        )
        .await
        .unwrap();
        assert!(elapsed >= stagger.as_millis());
        assert!(elapsed < budget.as_millis());
    }

    #[tokio::test]
    async fn socks5_udp_probe_cuts_over_silent_session_under_serial_limit() {
        let (entry, listener) = mock_socks5_proxy("127.0.0.1").await;
        let targets = [
            ("first.invalid", 19302),
            ("second.invalid", 19302),
            ("third.invalid", 3478),
        ];
        let stagger = Duration::from_millis(200);
        let budget = Duration::from_millis(1200);
        let server = async {
            let first =
                PinnedRelay::accept(&listener, Ipv4Addr::UNSPECIFIED.into(), targets[0]).await;
            let first_peer = first.peer;
            let second = accept_greeting(&listener, 0).await;
            drop(second);
            timeout(Duration::from_millis(600), first.expect_close())
                .await
                .expect("silent session must be cut over before the deadline");
            UdpSocket::bind(first_peer)
                .await
                .expect("probe released the first UDP port");
            let third =
                PinnedRelay::accept(&listener, Ipv4Addr::LOCALHOST.into(), targets[2]).await;
            third
                .send(&build_mock_stun_reply(&third.txid, true, &[]))
                .await;
            third.expect_close().await;
        };
        let elapsed = run_mock_probe(
            probe_udp_with_targets_until(&entry, &targets, stagger, Instant::now() + budget),
            server,
        )
        .await
        .unwrap();
        assert!(elapsed >= stagger.as_millis());
        assert!(elapsed < budget.as_millis());
    }

    #[tokio::test]
    async fn socks5_udp_probe_refusal_short_circuits_active_sessions() {
        let (entry, listener) = mock_socks5_proxy("127.0.0.1").await;
        let targets = [
            ("first.invalid", 19302),
            ("second.invalid", 19302),
            ("third.invalid", 3478),
        ];
        let stagger = Duration::from_millis(150);
        let budget = Duration::from_secs(3);
        let server = async {
            let first =
                PinnedRelay::accept(&listener, Ipv4Addr::LOCALHOST.into(), targets[0]).await;
            let mut second = accept_greeting(&listener, 0).await;
            second.write_all(&[5, 0]).await.unwrap();
            read_associate_request(&mut second).await;
            second.write_all(&[5, 7, 0, 1]).await.unwrap();
            timeout(Duration::from_millis(600), first.expect_close())
                .await
                .expect("protocol refusal must close the first association");
            assert_eq!(second.read(&mut [0]).await.unwrap(), 0);
            assert!(timeout(Duration::from_millis(200), listener.accept())
                .await
                .is_err());
        };
        let started = Instant::now();
        let error = run_mock_probe(
            probe_udp_with_targets_until(&entry, &targets, stagger, Instant::now() + budget),
            server,
        )
        .await
        .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(error.to_string(), "UDP_ASSOCIATE refused (rep=0x7)");
    }

    #[test]
    fn socks5_udp_resolves_mapped_relay_addresses_to_ipv4() {
        let port = 3478;
        let mapped = IpAddr::V6(Ipv4Addr::LOCALHOST.to_ipv6_mapped());
        let expected = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port);
        let explicit = resolve_udp_relay(SocketAddr::new(mapped, port), || {
            panic!("explicit relay must not use the TCP peer")
        })
        .unwrap();
        assert_eq!(explicit, expected);

        let peer = SocketAddr::new(mapped, 1080);
        for unspecified in [Ipv4Addr::UNSPECIFIED.into(), Ipv6Addr::UNSPECIFIED.into()] {
            let relay = resolve_udp_relay(SocketAddr::new(unspecified, port), || Ok(peer)).unwrap();
            assert_eq!(relay, expected);
        }
    }

    #[tokio::test]
    async fn socks5_udp_probe_unwraps_explicit_ipv4_mapped_ipv6_relay() {
        let (entry, listener) = mock_socks5_proxy("127.0.0.1").await;
        let server = async {
            let advertised = Ipv4Addr::LOCALHOST.to_ipv6_mapped().into();
            let relay = PinnedRelay::accept(&listener, advertised, STUN_TARGETS[0]).await;
            assert!(relay.peer.is_ipv4());
            relay
                .send(&build_mock_stun_reply(&relay.txid, true, &[]))
                .await;
            relay.expect_close().await;
        };
        run_mock_probe(probe_udp(&entry), server).await.unwrap();
    }
}
