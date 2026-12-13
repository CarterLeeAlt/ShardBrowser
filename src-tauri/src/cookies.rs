// Cookie import/export for ShardX profiles (Chromium Cookies sqlite v24).
// v10 blob = "v10" + cipher; plaintext = SHA256(host) + value.
// Windows uses AES-256-GCM with the DPAPI-unwrapped Local State
// os_crypt.encrypted_key.

use crate::profile;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// Tool-friendly cookie shape (httpOnly / sameSite camelCase aliases accepted).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Cookie {
    pub domain: String,
    pub name: String,
    pub value: String,
    #[serde(default = "default_path")]
    pub path: String,
    /// Unix seconds; None = session cookie.
    #[serde(default)]
    pub expires: Option<f64>,
    #[serde(default)]
    pub secure: bool,
    #[serde(default, alias = "httpOnly")]
    pub http_only: bool,
    /// "Strict" | "Lax" | "None" | "unspecified" (case-insensitive).
    #[serde(default, alias = "sameSite")]
    pub same_site: Option<String>,
    #[serde(default)]
    pub top_frame_site_key: String,
    #[serde(default = "default_cross_site_ancestor")]
    pub has_cross_site_ancestor: bool,
    #[serde(default)]
    pub source_scheme: Option<i64>,
    #[serde(default)]
    pub source_port: Option<i64>,
    #[serde(default)]
    pub source_type: i64,
    #[serde(default = "default_priority")]
    pub priority: i64,
}

fn default_cross_site_ancestor() -> bool {
    true
}
fn default_priority() -> i64 {
    1
}

fn default_path() -> String {
    "/".to_string()
}

// Chromium time = µs since 1601-01-01.
const WIN_EPOCH_DELTA_SECS: i64 = 11_644_473_600;

fn chromium_to_unix_secs(micros: i64) -> f64 {
    micros as f64 / 1_000_000.0 - WIN_EPOCH_DELTA_SECS as f64
}
fn unix_to_chromium(secs: f64) -> i64 {
    ((secs + WIN_EPOCH_DELTA_SECS as f64) * 1_000_000.0) as i64
}
fn now_chromium() -> i64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    unix_to_chromium(now)
}

// ---- Windows OSCrypt key + cipher ----

/// Resolved Windows OSCrypt key.
struct Crypt {
    key: Vec<u8>,
}

impl Crypt {
    /// Read or mint the profile's DPAPI-protected os_crypt.encrypted_key.
    fn open(udd: &Path) -> Result<Self> {
        Ok(Self {
            key: os_crypt_key(udd)?,
        })
    }

    fn decrypt(&self, encrypted: &[u8], plain: &str) -> Result<String> {
        // Legacy rows: value in `value` column, no v10 blob.
        if encrypted.is_empty() {
            return Ok(plain.to_string());
        }
        anyhow::ensure!(
            encrypted.starts_with(b"v10"),
            "Unsupported browser Cookie encryption; export was stopped to avoid losing values"
        );
        let plaintext = cipher_decrypt(&self.key, &encrypted[3..])
            .context("could not authenticate encrypted Chromium cookie")?;
        Ok(String::from_utf8_lossy(&strip_host_prefix(plaintext)).into_owned())
    }

    fn encrypt(&self, host: &str, value: &str) -> Vec<u8> {
        // 32-byte SHA256(host) prefix per Chromium ≥130.
        let mut plaintext = Sha256::digest(host.as_bytes()).to_vec();
        plaintext.extend_from_slice(value.as_bytes());
        let body = cipher_encrypt(&self.key, &plaintext);
        let mut out = Vec::with_capacity(3 + body.len());
        out.extend_from_slice(b"v10");
        out.extend_from_slice(&body);
        out
    }
}

/// Strip the 32-byte SHA256(host) domain prefix.
fn strip_host_prefix(mut pt: Vec<u8>) -> Vec<u8> {
    if pt.len() >= 32 {
        pt.drain(0..32);
    }
    pt
}

// ---- DPAPI key + AES-256-GCM ----
fn os_crypt_key(udd: &Path) -> Result<Vec<u8>> {
    win::os_crypt_key(udd)
}

/// Export the profile's raw 32-byte OSCrypt key. Profile backups
/// carry this key so the unchanged Chromium databases can be restored under a
/// different Windows user and re-wrapped with that user's DPAPI credentials.
pub fn export_os_crypt_key(udd: &Path) -> Result<Vec<u8>> {
    os_crypt_key(udd)
}

/// Install an existing OSCrypt key into a restored Local State file, wrapping
/// it with the current Windows user's DPAPI credentials without changing the
/// underlying key used by Cookies, Login Data, and other Chromium stores.
pub fn install_os_crypt_key(udd: &Path, key: &[u8]) -> Result<()> {
    if key.len() != 32 {
        anyhow::bail!("restored OSCrypt key must be exactly 32 bytes");
    }
    win::write_key(&udd.join("Local State"), key)
}

pub(crate) struct LoginKey {
    pub(crate) fingerprint: [u8; 32],
    pub(crate) current: Option<zeroize::Zeroizing<Vec<u8>>>,
    pub(crate) audited: bool,
}

/// Inspect Chromium's existing credentials without initializing a new key.
pub(crate) fn inspect_login_key(udd: &Path) -> Result<Option<LoginKey>> {
    win::inspect_login_key(&udd.join("Local State"))
}

pub(crate) fn prepare_login_key(udd: &Path, key: &[u8]) -> Result<(Vec<u8>, [u8; 32])> {
    win::prepare_login_key(&udd.join("Local State"), key)
}

fn cipher_decrypt(key: &[u8], body: &[u8]) -> Option<Vec<u8>> {
    win::gcm_decrypt(key, body)
}
fn cipher_encrypt(key: &[u8], plaintext: &[u8]) -> Vec<u8> {
    win::gcm_encrypt(key, plaintext)
}

mod win {
    use aes_gcm::{
        aead::{Aead, KeyInit},
        Aes256Gcm, Key, Nonce,
    };
    use anyhow::{anyhow, Context, Result};
    use base64::{engine::general_purpose::STANDARD, Engine};
    use sha2::{Digest, Sha256};
    use std::path::Path;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_AUDIT, CRYPTPROTECT_UI_FORBIDDEN,
        CRYPT_INTEGER_BLOB,
    };
    use zeroize::{Zeroize, Zeroizing};

    const DPAPI_TAG: &[u8] = b"DPAPI";

    fn rand_bytes<const N: usize>() -> [u8; N] {
        let mut b = [0u8; N];
        getrandom::getrandom(&mut b).expect("getrandom");
        b
    }

    // v10 body = nonce(12) || ciphertext || tag(16)
    pub fn gcm_decrypt(key: &[u8], body: &[u8]) -> Option<Vec<u8>> {
        if key.len() != 32 || body.len() < 12 + 16 {
            return None;
        }
        let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
        let (nonce, ct) = body.split_at(12);
        cipher.decrypt(Nonce::from_slice(nonce), ct).ok()
    }

    pub fn gcm_encrypt(key: &[u8], plaintext: &[u8]) -> Vec<u8> {
        let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
        let nonce = rand_bytes::<12>();
        let ct = cipher
            .encrypt(Nonce::from_slice(&nonce), plaintext)
            .expect("gcm encrypt");
        let mut out = Vec::with_capacity(12 + ct.len());
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&ct);
        out
    }

    // ---- DPAPI wrap/unwrap ----
    unsafe fn dpapi(input: &[u8], protect: bool) -> Result<Vec<u8>> {
        let in_blob = CRYPT_INTEGER_BLOB {
            cbData: input.len() as u32,
            pbData: input.as_ptr() as *mut u8,
        };
        let mut out_blob = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        let ok = if protect {
            let description: Vec<u16> = "ShardX Browser".encode_utf16().chain(Some(0)).collect();
            CryptProtectData(
                &in_blob,
                description.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_AUDIT | CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_blob,
            )
        } else {
            CryptUnprotectData(
                &in_blob,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_blob,
            )
        };
        if ok == 0 {
            return Err(anyhow!(
                "DPAPI {} failed",
                if protect { "protect" } else { "unprotect" }
            ));
        }
        let bytes = std::slice::from_raw_parts_mut(out_blob.pbData, out_blob.cbData as usize);
        let out = bytes.to_vec();
        if !protect {
            bytes.zeroize();
        }
        LocalFree(out_blob.pbData as _);
        Ok(out)
    }

    /// Read os_crypt key, or mint+persist one for never-launched profiles.
    pub fn os_crypt_key(udd: &Path) -> Result<Vec<u8>> {
        let ls_path = udd.join("Local State");
        if let Some(key) = read_key(&ls_path)? {
            return Ok(key);
        }
        let key = rand_bytes::<32>().to_vec();
        write_key(&ls_path, &key)?;
        Ok(key)
    }

    fn read_key(ls_path: &Path) -> Result<Option<Vec<u8>>> {
        let json = read_state(ls_path)?;
        wrapped_key(&json)?
            .map(|blob| unsafe { dpapi(&blob, false) })
            .transpose()
    }

    fn read_state(path: &Path) -> Result<serde_json::Value> {
        let json: serde_json::Value = match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).context("parse Local State")?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
            Err(error) => return Err(error).context("read Local State"),
        };
        anyhow::ensure!(json.is_object(), "Invalid Chromium Local State");
        anyhow::ensure!(
            json.get("os_crypt").is_none_or(|value| value.is_object()),
            "Invalid Chromium encryption settings"
        );
        Ok(json)
    }

    fn wrapped_key(json: &serde_json::Value) -> Result<Option<Vec<u8>>> {
        let Some(value) = json["os_crypt"].get("encrypted_key") else {
            return Ok(None);
        };
        let encoded = value.as_str().context("Invalid Chromium encrypted key")?;
        if encoded.is_empty() {
            return Ok(None);
        }
        let blob = STANDARD.decode(encoded).context("base64 encrypted_key")?;
        anyhow::ensure!(
            blob.starts_with(DPAPI_TAG) && blob.len() > DPAPI_TAG.len(),
            "encrypted_key missing DPAPI tag"
        );
        Ok(Some(blob[DPAPI_TAG.len()..].to_vec()))
    }

    pub fn inspect_login_key(ls_path: &Path) -> Result<Option<super::LoginKey>> {
        let json = read_state(ls_path)?;
        let app_bound = &json["os_crypt"]["app_bound_encrypted_key"];
        anyhow::ensure!(
            app_bound.is_null() || app_bound.as_str() == Some(""),
            "Browser uses device-bound encryption"
        );
        let Some(wrapped) = wrapped_key(&json)? else {
            return Ok(None);
        };
        let current = unsafe { dpapi(&wrapped, false) }.ok().map(Zeroizing::new);
        anyhow::ensure!(
            current.as_ref().is_none_or(|key| key.len() == 32),
            "Invalid Chromium encrypted key"
        );
        Ok(Some(super::LoginKey {
            fingerprint: Sha256::digest(wrapped).into(),
            current,
            audited: json["os_crypt"]["audit_enabled"].as_bool().unwrap_or(false),
        }))
    }

    pub fn prepare_login_key(ls_path: &Path, key: &[u8]) -> Result<(Vec<u8>, [u8; 32])> {
        let mut json = read_state(ls_path)?;
        let wrapped = unsafe { dpapi(key, true)? };
        let fingerprint = Sha256::digest(&wrapped).into();
        let mut tagged = DPAPI_TAG.to_vec();
        tagged.extend_from_slice(&wrapped);
        json["os_crypt"]["encrypted_key"] = serde_json::Value::String(STANDARD.encode(&tagged));
        json["os_crypt"]["audit_enabled"] = serde_json::Value::Bool(true);
        Ok((serde_json::to_vec(&json)?, fingerprint))
    }

    pub fn write_key(ls_path: &Path, key: &[u8]) -> Result<()> {
        let (bytes, _) = prepare_login_key(ls_path, key)?;
        crate::store::atomic_write(ls_path, &bytes)
    }
}

fn samesite_to_str(v: i64) -> &'static str {
    match v {
        0 => "None",
        1 => "Lax",
        2 => "Strict",
        _ => "unspecified",
    }
}
fn samesite_from_str(s: Option<&str>) -> i64 {
    match s.map(|x| x.to_ascii_lowercase()).as_deref() {
        Some("none") => 0,
        Some("lax") => 1,
        Some("strict") => 2,
        _ => -1,
    }
}

/// Path to the profile's Cookies SQLite DB; Default/ or Default/Network/.
fn cookies_db_path(udd: &Path) -> PathBuf {
    let primary = udd.join("Default").join("Cookies");
    if primary.exists() {
        return primary;
    }
    let alt = udd.join("Default").join("Network").join("Cookies");
    if alt.exists() {
        return alt;
    }
    primary
}

/// Export decrypted cookies.
pub fn export(profile_id: &str) -> Result<Vec<Cookie>> {
    // Never read a live Chromium cookie store. Windows holds this file without
    // read sharing, and a clean browser shutdown is required to flush the latest
    // WAL state. Stopping the browser remains an explicit user action.
    if crate::is_profile_running(profile_id) {
        anyhow::bail!(
            "this profile is still running; close the browser manually before exporting cookies"
        );
    }

    let udd = profile::user_data_dir(profile_id)?;
    let path = cookies_db_path(&udd);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let crypt = Crypt::open(&udd)?;
    // Read-only keeps stopped-profile exports from mutating the database.
    let conn =
        rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| {
                anyhow::anyhow!(
                    "cannot read Cookie database {}: {e}; stop the browser profile and try again",
                    path.display()
                )
            })?;

    let mut stmt = conn.prepare(
        "SELECT host_key, name, value, encrypted_value, path, expires_utc, \
         is_secure, is_httponly, has_expires, samesite, top_frame_site_key, \
         has_cross_site_ancestor, source_scheme, source_port, source_type, priority FROM cookies",
    )?;
    let rows = stmt.query_map([], |r| {
        let host: String = r.get(0)?;
        let name: String = r.get(1)?;
        let plain: String = r.get(2)?;
        let enc: Vec<u8> = r.get(3)?;
        let path: String = r.get(4)?;
        let expires_utc: i64 = r.get(5)?;
        let is_secure: i64 = r.get(6)?;
        let is_httponly: i64 = r.get(7)?;
        let has_expires: i64 = r.get(8)?;
        let samesite: i64 = r.get(9)?;
        Ok(Cookie {
            value: crypt.decrypt(&enc, &plain).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    3,
                    rusqlite::types::Type::Blob,
                    Box::new(std::io::Error::other(error.to_string())),
                )
            })?,
            domain: host,
            name,
            path,
            expires: if has_expires != 0 {
                Some(chromium_to_unix_secs(expires_utc))
            } else {
                None
            },
            secure: is_secure != 0,
            http_only: is_httponly != 0,
            same_site: Some(samesite_to_str(samesite).to_string()),
            top_frame_site_key: r.get(10)?,
            has_cross_site_ancestor: r.get::<_, i64>(11)? != 0,
            source_scheme: Some(r.get(12)?),
            source_port: Some(r.get(13)?),
            source_type: r.get(14)?,
            priority: r.get(15)?,
        })
    })?;
    let mut out = Vec::new();
    for c in rows {
        out.push(c?);
    }
    Ok(out)
}

/// Replace all cookies with the supplied v10-encrypted set.
/// Caller MUST stop the profile first.
pub fn import(profile_id: &str, cookies: &[Cookie]) -> Result<usize> {
    let udd = profile::user_data_dir(profile_id)?;
    let path = cookies_db_path(&udd);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let crypt = Crypt::open(&udd)?;
    let conn =
        rusqlite::Connection::open(&path).with_context(|| format!("open {}", path.display()))?;
    ensure_schema(&conn)?;

    let now = now_chromium();
    let tx = conn.unchecked_transaction()?;
    // Clearing and inserting share one transaction: any encryption/database
    // failure rolls the deletion back, so the previous cookie store remains
    // intact instead of being left empty or partially imported.
    tx.execute("DELETE FROM cookies", [])?;
    {
        let mut stmt = tx.prepare(
            "INSERT OR REPLACE INTO cookies (\
             creation_utc, host_key, top_frame_site_key, name, value, encrypted_value, \
             path, expires_utc, is_secure, is_httponly, last_access_utc, has_expires, \
             is_persistent, priority, samesite, source_scheme, source_port, \
             last_update_utc, source_type, has_cross_site_ancestor) \
              VALUES (?1, ?2, ?16, ?3, '', ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?19, ?12, ?13, ?14, ?15, ?18, ?17)",
        )?;
        for c in cookies {
            let enc = crypt.encrypt(&c.domain, &c.value);
            let has_expires = c.expires.is_some();
            let expires_utc = c.expires.map(unix_to_chromium).unwrap_or(0);
            let source_scheme = c.source_scheme.unwrap_or(if c.secure { 2 } else { 1 });
            let source_port = c.source_port.unwrap_or(if c.secure { 443 } else { 80 });
            stmt.execute(rusqlite::params![
                now,
                c.domain,
                c.name,
                enc,
                c.path,
                expires_utc,
                c.secure as i64,
                c.http_only as i64,
                now,
                has_expires as i64,
                has_expires as i64,
                samesite_from_str(c.same_site.as_deref()),
                source_scheme,
                source_port,
                now,
                c.top_frame_site_key,
                c.has_cross_site_ancestor as i64,
                c.source_type,
                c.priority,
            ])?;
        }
    }
    let imported = tx.query_row("SELECT count(*) FROM cookies", [], |row| row.get(0))?;
    tx.commit()?;
    Ok(imported)
}

/// Create cookies table + meta to match Chromium v24 schema for a fresh DB.
fn ensure_schema(conn: &rusqlite::Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS meta (key LONGVARCHAR NOT NULL UNIQUE PRIMARY KEY, value LONGVARCHAR);\
         INSERT OR IGNORE INTO meta (key, value) VALUES ('version', '24');\
         INSERT OR IGNORE INTO meta (key, value) VALUES ('last_compatible_version', '24');\
         CREATE TABLE IF NOT EXISTS cookies (\
            creation_utc INTEGER NOT NULL, host_key TEXT NOT NULL, \
            top_frame_site_key TEXT NOT NULL, name TEXT NOT NULL, value TEXT NOT NULL, \
            encrypted_value BLOB NOT NULL, path TEXT NOT NULL, expires_utc INTEGER NOT NULL, \
            is_secure INTEGER NOT NULL, is_httponly INTEGER NOT NULL, last_access_utc INTEGER NOT NULL, \
            has_expires INTEGER NOT NULL, is_persistent INTEGER NOT NULL, priority INTEGER NOT NULL, \
            samesite INTEGER NOT NULL, source_scheme INTEGER NOT NULL, source_port INTEGER NOT NULL, \
            last_update_utc INTEGER NOT NULL, source_type INTEGER NOT NULL, \
            has_cross_site_ancestor INTEGER NOT NULL);\
         CREATE UNIQUE INDEX IF NOT EXISTS cookies_unique_index ON cookies (\
            host_key, top_frame_site_key, has_cross_site_ancestor, name, path, source_scheme, source_port);",
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partitioned_cookie_roundtrip_keeps_identity_and_reports_database_count() {
        let _test = crate::store::TestStore::new();
        let id = "cookie-roundtrip";
        install_os_crypt_key(&profile::user_data_dir(id).unwrap(), &[7; 32]).unwrap();
        let cookie = |partition: &str, ancestor: bool| {
            serde_json::from_value::<Cookie>(serde_json::json!({
            "domain": ".example.test", "name": "session", "value": format!("secret-{partition}-{ancestor}"), "path": "/",
            "secure": true, "http_only": true, "same_site": "None", "expires": 1900000000.25,
            "top_frame_site_key": partition, "has_cross_site_ancestor": ancestor,
            "source_scheme": 2, "source_port": 8443, "source_type": 1, "priority": 2
        })).unwrap()
        };
        let cookies = vec![
            cookie("https://one.test", true),
            cookie("https://two.test", true),
            cookie("https://one.test", false),
        ];
        assert_eq!(import(id, &cookies).unwrap(), 3);
        let exported = export(id).unwrap();
        for expected in &cookies {
            assert!(exported
                .iter()
                .any(|actual| serde_json::to_value(actual).unwrap()
                    == serde_json::to_value(expected).unwrap()));
        }
        let mut duplicate = cookies.clone();
        duplicate.push(cookies[0].clone());
        assert_eq!(import(id, &duplicate).unwrap(), 3);
        let crypt = Crypt::open(&profile::user_data_dir(id).unwrap()).unwrap();
        assert!(crypt.decrypt(b"v20unsupported", "").is_err());
    }
}
