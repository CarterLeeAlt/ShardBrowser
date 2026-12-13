//! Password-protected Chromium key recovery for the launcher workspace.
use crate::{cookies, operations, process, profile, protected_data, store};
use anyhow::{anyhow, ensure, Context, Result};
use argon2::{Algorithm, Argon2, Params, Version};
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
};
use zeroize::Zeroizing;

const VAULT_FILE: &str = "portable-login.json";
pub(crate) const PROFILE_KEY_FILE: &str = "portable-login-key.json";
const LOCAL_PURPOSE: &[u8] = b"ShardX Launcher/portable-login/v1";
pub(crate) const UNLOCK_REQUIRED: &str =
    "Unlock the portable directory in Settings before starting browsers";
const INVALID_PASSWORD: &str = "The recovery password is incorrect or the recovery data is damaged";
const KEY_MISMATCH: &str = "The recovery data does not match this browser's encryption key";
const KEY_UNAVAILABLE: &str = "This Windows account cannot read the browser's encryption key";
const KEY_MISSING: &str = "Browser login data exists but its encryption key is missing";
const LOGIN_DATA_FILES: &[&str] = &[
    "Cookies",
    "Network/Cookies",
    "Login Data",
    "Login Data For Account",
];

type Secret = Zeroizing<[u8; 32]>;

#[derive(Serialize, Deserialize)]
struct Sealed {
    nonce: [u8; 12],
    ciphertext: Vec<u8>,
}

#[derive(Serialize, Deserialize)]
struct Vault {
    version: u8,
    id: uuid::Uuid,
    salt: [u8; 16],
    password_key: Sealed,
    local_key: protected_data::ProtectedBlob,
}

#[derive(Serialize, Deserialize)]
struct ProfileKey {
    fingerprint: [u8; 32],
    key: Sealed,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Status {
    state: &'static str,
    directory: PathBuf,
    browsers: Vec<BrowserStatus>,
}

#[derive(Debug, Serialize)]
struct BrowserStatus {
    id: String,
    name: String,
    path: PathBuf,
    state: &'static str,
    reason: Option<String>,
}

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::getrandom(&mut bytes)
        .map_err(|error| anyhow!("Generate recovery material: {error}"))?;
    Ok(bytes)
}

fn password_key(password: &str, salt: &[u8; 16]) -> Result<Secret> {
    // RFC 9106's second recommended option fits desktop memory budgets.
    let params = Params::new(64 * 1024, 3, 4, Some(32)).map_err(|error| anyhow!("{error}"))?;
    let mut bytes = Secret::new([0; 32]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(password.as_bytes(), salt, bytes.as_mut())
        .map_err(|error| anyhow!("{error}"))?;
    Ok(bytes)
}

fn cipher(key: &[u8]) -> Result<LessSafeKey> {
    Ok(LessSafeKey::new(
        UnboundKey::new(&AES_256_GCM, key).map_err(|_| anyhow!("Invalid recovery key"))?,
    ))
}

impl Sealed {
    fn new(key: &[u8], aad: &[u8], plaintext: &[u8]) -> Result<Self> {
        let nonce = random()?;
        let mut ciphertext = Zeroizing::new(plaintext.to_vec());
        cipher(key)?
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(aad),
                &mut *ciphertext,
            )
            .map_err(|_| anyhow!("Protect recovery data"))?;
        Ok(Self {
            nonce,
            ciphertext: ciphertext.to_vec(),
        })
    }

    fn open(&self, key: &[u8], aad: &[u8], error: &'static str) -> Result<Secret> {
        let mut ciphertext = Zeroizing::new(self.ciphertext.clone());
        let plaintext = cipher(key)?
            .open_in_place(
                Nonce::assume_unique_for_key(self.nonce),
                Aad::from(aad),
                &mut ciphertext,
            )
            .map_err(|_| anyhow!(error))?;
        Ok(Secret::new(
            plaintext.try_into().map_err(|_| anyhow!(error))?,
        ))
    }
}

fn read_optional<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .with_context(|| format!("Invalid recovery data at {}", path.display()))
            .map(Some),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => {
            Err(error).with_context(|| format!("Read recovery data at {}", path.display()))
        }
    }
}

impl Vault {
    fn read(root: &Path) -> Result<Option<Self>> {
        let vault: Option<Self> = read_optional(&root.join(VAULT_FILE))?;
        ensure!(
            vault.as_ref().is_none_or(|vault| vault.version == 1),
            "Unsupported recovery data version"
        );
        Ok(vault)
    }

    fn new(id: uuid::Uuid, secret: &Secret, password: &str) -> Result<Self> {
        let salt = random()?;
        let password_key = password_key(password, &salt)?;
        Ok(Self {
            version: 1,
            id,
            salt,
            password_key: Sealed::new(password_key.as_ref(), id.as_bytes(), secret.as_ref())?,
            local_key: protected_data::protect(LOCAL_PURPOSE, secret.as_ref())?,
        })
    }

    fn local_secret(&self) -> Result<Secret> {
        let bytes = Zeroizing::new(
            protected_data::unprotect(LOCAL_PURPOSE, &self.local_key)
                .map_err(|_| crate::errors::conflict(UNLOCK_REQUIRED))?,
        );
        Ok(Secret::new(
            bytes
                .as_slice()
                .try_into()
                .context("Invalid recovery key")?,
        ))
    }

    fn profile_aad(&self, id: &str, fingerprint: &[u8; 32]) -> Vec<u8> {
        [self.id.as_bytes().as_slice(), fingerprint, id.as_bytes()].concat()
    }
}

fn has_login_data(data: &Path) -> Result<bool> {
    let directories = match fs::read_dir(data) {
        Ok(directories) => directories,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).context("Inspect browser data directory"),
    };
    for directory in directories {
        let directory = directory?;
        if !directory.file_type()?.is_dir() {
            continue;
        }
        for file in LOGIN_DATA_FILES {
            if directory.path().join(file).try_exists()? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub(crate) fn is_login_data_file(parts: &[&str]) -> bool {
    let [_, relative @ ..] = parts else {
        return false;
    };
    matches!(relative.len(), 1 | 2)
        && LOGIN_DATA_FILES.iter().any(|file| {
            let mut expected = file.split('/');
            relative.iter().all(|part| {
                expected
                    .next()
                    .is_some_and(|name| name.eq_ignore_ascii_case(part))
            }) && expected.next().is_none()
        })
}

fn check_login_without_recovery(
    inspection: Result<Option<cookies::LoginKey>>,
    protection_enabled: bool,
    has_login_data: impl FnOnce() -> Result<bool>,
) -> Result<Option<cookies::LoginKey>> {
    let key = if protection_enabled {
        inspection?
    } else {
        inspection.unwrap_or(None)
    };
    if let Some(existing) = &key {
        ensure!(
            existing.current.is_some(),
            crate::errors::conflict(KEY_UNAVAILABLE)
        );
    } else if protection_enabled {
        ensure!(!has_login_data()?, KEY_MISSING);
    }
    Ok(key)
}

pub(crate) fn backup_launch_check(root: &Path) -> Result<impl Fn(&Path, bool) -> Result<()>> {
    let vault = Vault::read(root)?;
    if let Some(vault) = &vault {
        vault.local_secret()?;
    }
    let protection_enabled = vault.is_some();
    Ok(move |data: &Path, has_login_data: bool| {
        check_login_without_recovery(cookies::inspect_login_key(data), protection_enabled, || {
            Ok(has_login_data)
        })
        .map(drop)
    })
}

struct KeyUpdate {
    local_state: Option<Vec<u8>>,
    recovery: ProfileKey,
}

enum BrowserKey {
    New,
    Registered,
    NeedsRegistration {
        key: Zeroizing<Vec<u8>>,
        audited_fingerprint: Option<[u8; 32]>,
    },
}

// Only unreadable DPAPI data whose wrapper matches the authenticated recovery
// record is eligible for replacement. A readable key can confirm a rewrap.
fn inspect_browser_key(
    vault: &Vault,
    secret: &Secret,
    id: &str,
    data: &Path,
) -> Result<BrowserKey> {
    let recovered: Option<ProfileKey> = read_optional(&data.join(PROFILE_KEY_FILE))?;
    let inspection = cookies::inspect_login_key(data);
    let existing = if recovered.is_none() {
        check_login_without_recovery(inspection, true, || has_login_data(data))?
    } else {
        inspection?
    };
    if let Some(existing) = existing {
        let previous = recovered
            .as_ref()
            .map(|entry| {
                entry.key.open(
                    secret.as_ref(),
                    &vault.profile_aad(id, &entry.fingerprint),
                    KEY_MISMATCH,
                )
            })
            .transpose()?;
        if let Some(current) = existing.current {
            if let Some(previous) = &previous {
                ensure!(current.as_slice() == previous.as_ref(), KEY_MISMATCH);
            }
            if existing.audited
                && recovered.is_some_and(|entry| entry.fingerprint == existing.fingerprint)
            {
                return Ok(BrowserKey::Registered);
            }
            Ok(BrowserKey::NeedsRegistration {
                key: current,
                audited_fingerprint: existing.audited.then_some(existing.fingerprint),
            })
        } else {
            let previous = previous.context(KEY_UNAVAILABLE)?;
            ensure!(
                recovered.is_some_and(|entry| entry.fingerprint == existing.fingerprint),
                KEY_MISMATCH
            );
            Ok(BrowserKey::NeedsRegistration {
                key: Zeroizing::new(previous.to_vec()),
                audited_fingerprint: None,
            })
        }
    } else {
        ensure!(recovered.is_none(), KEY_MISMATCH);
        Ok(BrowserKey::New)
    }
}

fn prepare_browser(
    vault: &Vault,
    secret: &Secret,
    id: &str,
    data: &Path,
    initialize: bool,
) -> Result<Option<KeyUpdate>> {
    let (key, audited_fingerprint) = match inspect_browser_key(vault, secret, id, data)? {
        BrowserKey::Registered => return Ok(None),
        BrowserKey::New if !initialize => return Ok(None),
        BrowserKey::New => (Zeroizing::new(random::<32>()?.to_vec()), None),
        BrowserKey::NeedsRegistration {
            key,
            audited_fingerprint,
        } => (key, audited_fingerprint),
    };
    let (local_state, fingerprint) = match audited_fingerprint {
        Some(fingerprint) => (None, fingerprint),
        None => {
            let (bytes, fingerprint) = cookies::prepare_login_key(data, &key)?;
            (Some(bytes), fingerprint)
        }
    };
    Ok(Some(KeyUpdate {
        local_state,
        recovery: ProfileKey {
            fingerprint,
            key: Sealed::new(secret.as_ref(), &vault.profile_aad(id, &fingerprint), &key)?,
        },
    }))
}

struct Transaction {
    stage: PathBuf,
    moves: Vec<profile::FileMove>,
    journal_owns_stage: bool,
}

impl Transaction {
    fn new(root: &Path) -> Self {
        Self {
            stage: root.join(format!(".portable-login-{}", uuid::Uuid::new_v4())),
            moves: Vec::new(),
            journal_owns_stage: false,
        }
    }

    fn replace(&mut self, destination: PathBuf, bytes: &[u8]) -> Result<()> {
        let staged = self.stage.join(format!("new-{}", self.moves.len()));
        store::publish_bytes(&staged, bytes)?;
        if destination.try_exists()? {
            self.moves.push(profile::FileMove {
                from: destination.clone(),
                to: self.stage.join(format!("original-{}", self.moves.len())),
            });
        }
        self.moves.push(profile::FileMove {
            from: staged,
            to: destination,
        });
        Ok(())
    }

    fn browser(&mut self, data: &Path, update: KeyUpdate) -> Result<()> {
        if let Some(bytes) = update.local_state {
            self.replace(data.join("Local State"), &bytes)?;
        }
        self.replace(
            data.join(PROFILE_KEY_FILE),
            &serde_json::to_vec(&update.recovery)?,
        )
    }

    fn commit(mut self) -> Result<()> {
        if self.moves.is_empty() {
            return Ok(());
        }
        let journal = store::profile_operation_journal_path()?;
        let backup = store::backup_path(&journal)?;
        let moves = std::mem::take(&mut self.moves);
        let result = profile::transfer_files(
            moves,
            Vec::new(),
            vec![self.stage.clone()],
            vec![self.stage.clone()],
        );
        self.journal_owns_stage = journal.exists() || backup.exists();
        result
    }
}

impl Drop for Transaction {
    fn drop(&mut self) {
        if !self.journal_owns_stage && self.stage.is_dir() {
            if let Err(error) = fs::remove_dir_all(&self.stage) {
                eprintln!("[portable login] remove staging directory: {error}");
            }
        }
    }
}

fn idle() -> Result<()> {
    process::ensure_lease_recovery_complete()?;
    operations::ensure_runtime_available()?;
    ensure!(
        process::Tracker::shared().active_profile_ids().is_empty(),
        "Close all browsers before setting up or unlocking portable login"
    );
    ensure!(
        operations::busy_profiles().is_empty(),
        "Wait for the current browser backup operation to finish"
    );
    profile::recover_interrupted_operations_locked()
}

fn browser_status(
    root: &Path,
    vault: &Vault,
    secret: &Secret,
    profile: profile::ProfileMeta,
) -> BrowserStatus {
    let path = root.join("user-data").join(&profile.id);
    let result = (|| -> Result<&'static str> {
        profile::validate_profile_id(&profile.id)?;
        Ok(
            match inspect_browser_key(vault, secret, &profile.id, &path)? {
                BrowserKey::NeedsRegistration { .. } => "pending",
                BrowserKey::Registered => "ready",
                BrowserKey::New => "new",
            },
        )
    })();
    let (state, reason) = match result {
        Ok("pending") => (
            "pending",
            Some("Start this browser here once before moving the directory".into()),
        ),
        Ok(state) => (state, None),
        Err(error) => ("pending", Some(error.to_string())),
    };
    BrowserStatus {
        id: profile.id,
        name: profile.name,
        path,
        state,
        reason,
    }
}

fn status_locked(root: &Path, vault: Option<&Vault>) -> Result<Status> {
    let Some(vault) = vault else {
        return Ok(Status {
            state: "disabled",
            directory: root.into(),
            browsers: Vec::new(),
        });
    };
    let Ok(secret) = vault.local_secret() else {
        return Ok(Status {
            state: "locked",
            directory: root.into(),
            browsers: Vec::new(),
        });
    };
    let browsers = profile::list_all()?
        .into_iter()
        .map(|profile| browser_status(root, vault, &secret, profile))
        .collect();
    Ok(Status {
        state: "enabled",
        directory: root.into(),
        browsers,
    })
}

pub(crate) fn status() -> Result<Status> {
    let _guard = process::lock_profile_resources()?;
    let root = store::config_root()?;
    profile::recover_interrupted_operations_locked()?;
    status_locked(&root, Vault::read(&root)?.as_ref())
}

pub(crate) fn set_password(password: String) -> Result<Status> {
    let password = Zeroizing::new(password);
    ensure!(
        password.chars().count() >= 12 && password.len() <= 1024,
        "Use a recovery password of at least 12 characters"
    );
    let _activity = operations::activity();
    let _guard = process::lock_profile_resources()?;
    idle()?;
    let root = store::config_root()?;
    let (id, secret) = match Vault::read(&root)? {
        Some(vault) => (vault.id, vault.local_secret()?),
        None => (uuid::Uuid::new_v4(), Secret::new(random()?)),
    };
    let vault = Vault::new(id, &secret, &password)?;
    let mut transaction = Transaction::new(&root);
    for profile in profile::list_all()? {
        profile::validate_profile_id(&profile.id)?;
        let data = root.join("user-data").join(&profile.id);
        if let Ok(Some(update)) = prepare_browser(&vault, &secret, &profile.id, &data, false) {
            transaction.browser(&data, update)?;
        }
    }
    transaction.replace(root.join(VAULT_FILE), &serde_json::to_vec(&vault)?)?;
    transaction.commit()?;
    status_locked(&root, Some(&vault))
}

pub(crate) fn unlock(password: String) -> Result<Status> {
    let password = Zeroizing::new(password);
    ensure!(password.len() <= 1024, INVALID_PASSWORD);
    let _activity = operations::activity();
    let _guard = process::lock_profile_resources()?;
    idle()?;
    let root = store::config_root()?;
    let mut vault = Vault::read(&root)?.context("Portable login is not enabled")?;
    let derived = password_key(&password, &vault.salt)?;
    let secret =
        vault
            .password_key
            .open(derived.as_ref(), vault.id.as_bytes(), INVALID_PASSWORD)?;
    let mut transaction = Transaction::new(&root);
    for profile in profile::list_all()? {
        profile::validate_profile_id(&profile.id)?;
        let data = root.join("user-data").join(&profile.id);
        // Profiles outside the recovery set stay readable on their original
        // Windows account and are reported after unlocking the rest.
        if !data.join(PROFILE_KEY_FILE).try_exists()? {
            continue;
        }
        if let Some(update) = prepare_browser(&vault, &secret, &profile.id, &data, false)
            .map_err(|error| anyhow!("{} ({})\n{error}", profile.name, profile.id))?
        {
            transaction.browser(&data, update)?;
        }
    }
    vault.local_key = protected_data::protect(LOCAL_PURPOSE, secret.as_ref())?;
    transaction.replace(root.join(VAULT_FILE), &serde_json::to_vec(&vault)?)?;
    transaction.commit()?;
    status_locked(&root, Some(&vault))
}

fn check_unprotected_browser(data: &Path) -> Result<()> {
    ensure!(
        !data.join(PROFILE_KEY_FILE).try_exists()?,
        crate::errors::conflict(
            "Portable login settings are missing. Use the complete portable directory."
        )
    );
    check_login_without_recovery(cookies::inspect_login_key(data), false, || Ok(false)).map(drop)
}

pub(crate) fn launch_blockers(
    root: &Path,
    profiles: &[profile::ProfileMeta],
) -> std::collections::HashMap<String, String> {
    let protection = Vault::read(root).and_then(|vault| {
        vault
            .map(|vault| vault.local_secret().map(|secret| (vault, secret)))
            .transpose()
    });
    let user_data = root.join("user-data");
    profiles
        .iter()
        .filter_map(|profile| {
            let reason = match &protection {
                Ok(protection) => {
                    let path = user_data.join(&profile.id);
                    let check =
                        profile::validate_profile_id(&profile.id).and_then(|()| match protection {
                            Some((vault, secret)) => {
                                inspect_browser_key(vault, secret, &profile.id, &path).map(drop)
                            }
                            None => check_unprotected_browser(&path),
                        });
                    check.err()?.to_string()
                }
                Err(error) => error.to_string(),
            };
            Some((profile.id.clone(), reason))
        })
        .collect()
}

pub(crate) fn prepare_launch(id: &str, temporary: bool) -> Result<()> {
    let _guard = process::lock_profile_resources()?;
    profile::recover_interrupted_operations_locked()?;
    let root = store::config_root()?;
    let data = root.join("user-data").join(id);
    let Some(vault) = Vault::read(&root)? else {
        return check_unprotected_browser(&data);
    };
    let secret = vault.local_secret()?;
    if temporary {
        return Ok(());
    }
    let update = prepare_browser(&vault, &secret, id, &data, true)
        .map_err(|error| crate::errors::conflict(error.to_string()))?;
    if let Some(update) = update {
        let mut transaction = Transaction::new(&root);
        transaction.browser(&data, update)?;
        transaction.commit()?;
        crate::notify_store_changed("portable-login");
    }
    Ok(())
}

/// Restore a sidecar from the recycle bin, or enroll an imported data directory
/// before the caller publishes it. The caller holds the profile resource lock.
pub(crate) fn prepare_restored_data(id: &str, data: &Path) -> Result<()> {
    let root = store::config_root()?;
    if let Some(vault) = Vault::read(&root)? {
        let secret = vault.local_secret()?;
        if let Some(update) = prepare_browser(&vault, &secret, id, data, false)? {
            let mut transaction = Transaction::new(&root);
            transaction.browser(data, update)?;
            transaction.commit()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD, Engine};
    use serde_json::json;

    const PASSWORD: &str = "fixture recovery password";

    fn browser(id: &str) -> PathBuf {
        let mut browser: profile::StoredProfile =
            serde_json::from_value(json!({ "_meta": { "id": id }, "name": id })).unwrap();
        profile::save_raw(&mut browser).unwrap();
        profile::user_data_dir(id).unwrap()
    }

    // A real DPAPI blob protected with separate entropy exercises the same
    // unavailable-key path as copying data from a different Windows account.
    fn simulate_other_windows(root: &Path, browsers: &[(&str, &Path, [u8; 32])]) {
        use sha2::{Digest, Sha256};

        let mut vault = Vault::read(root).unwrap().unwrap();
        let secret = vault.local_secret().unwrap();
        vault.local_key =
            protected_data::protect(b"another Windows account", secret.as_ref()).unwrap();
        fs::write(root.join(VAULT_FILE), serde_json::to_vec(&vault).unwrap()).unwrap();
        for (id, data, key) in browsers {
            let protected = protected_data::protect(b"another Windows account", key).unwrap();
            let wrapped = STANDARD.decode(protected.blob).unwrap();
            let fingerprint = Sha256::digest(&wrapped).into();
            let tagged = [b"DPAPI".as_slice(), &wrapped].concat();
            fs::write(
                data.join("Local State"),
                serde_json::to_vec(&json!({
                    "test_setting": "preserved",
                    "os_crypt": { "encrypted_key": STANDARD.encode(tagged), "audit_enabled": true }
                }))
                .unwrap(),
            )
            .unwrap();
            let sidecar = ProfileKey {
                fingerprint,
                key: Sealed::new(secret.as_ref(), &vault.profile_aad(id, &fingerprint), key)
                    .unwrap(),
            };
            fs::write(
                data.join(PROFILE_KEY_FILE),
                serde_json::to_vec(&sidecar).unwrap(),
            )
            .unwrap();
        }
    }

    #[test]
    fn restores_original_keys_when_windows_can_no_longer_read_them() {
        let test = store::TestStore::new();
        let first = browser("first-browser");
        let second = browser("second-browser");
        let first_key = [17; 32];
        let second_key = [42; 32];
        cookies::install_os_crypt_key(&first, &first_key).unwrap();
        cookies::install_os_crypt_key(&second, &second_key).unwrap();
        assert_eq!(status().unwrap().state, "disabled");
        assert!(set_password(PASSWORD.into())
            .unwrap()
            .browsers
            .iter()
            .all(|browser| browser.state == "ready"));
        simulate_other_windows(
            &test.root,
            &[
                ("first-browser", &first, first_key),
                ("second-browser", &second, second_key),
            ],
        );
        assert_eq!(status().unwrap().state, "locked");
        assert_eq!(
            prepare_launch("first-browser", false)
                .unwrap_err()
                .to_string(),
            UNLOCK_REQUIRED
        );
        let local_state = first.join("Local State");
        let before = fs::read(&local_state).unwrap();
        let recovery = fs::read(test.root.join(VAULT_FILE)).unwrap();
        assert_eq!(
            unlock("incorrect password".into()).unwrap_err().to_string(),
            INVALID_PASSWORD
        );
        assert_eq!(fs::read(&local_state).unwrap(), before);
        assert_eq!(fs::read(test.root.join(VAULT_FILE)).unwrap(), recovery);

        let second_sidecar = second.join(PROFILE_KEY_FILE);
        let valid_sidecar = fs::read(&second_sidecar).unwrap();
        fs::copy(first.join(PROFILE_KEY_FILE), &second_sidecar).unwrap();
        assert!(unlock(PASSWORD.into())
            .unwrap_err()
            .to_string()
            .contains(KEY_MISMATCH));
        assert_eq!(fs::read(&local_state).unwrap(), before);
        assert_eq!(fs::read(test.root.join(VAULT_FILE)).unwrap(), recovery);
        assert_eq!(status().unwrap().state, "locked");
        fs::write(&second_sidecar, valid_sidecar).unwrap();

        assert!(unlock(PASSWORD.into())
            .unwrap()
            .browsers
            .iter()
            .all(|browser| browser.state == "ready"));
        assert_eq!(cookies::export_os_crypt_key(&first).unwrap(), first_key);
        assert_eq!(cookies::export_os_crypt_key(&second).unwrap(), second_key);
        let restored: serde_json::Value =
            serde_json::from_slice(&fs::read(&local_state).unwrap()).unwrap();
        assert_eq!(restored["test_setting"], "preserved");
        prepare_launch("first-browser", false).unwrap();
    }

    #[test]
    fn prepares_new_browsers_and_changes_password_without_changing_profile_keys() {
        let test = store::TestStore::new();
        let new_data = browser("new-browser");
        let first_status = set_password(PASSWORD.into()).unwrap();
        assert_eq!(first_status.browsers[0].state, "new");
        assert!(!new_data.join("Local State").exists());
        prepare_launch("new-browser", false).unwrap();
        let key = cookies::export_os_crypt_key(&new_data).unwrap();
        assert_eq!(status().unwrap().browsers[0].state, "ready");
        assert!(crate::profile_backup::user_data_sources(&new_data)
            .unwrap()
            .iter()
            .all(|entry| entry.relative != Path::new(PROFILE_KEY_FILE)));
        set_password("another fixture password".into()).unwrap();
        let vault = Vault::read(&test.root).unwrap().unwrap();
        let old = password_key(PASSWORD, &vault.salt).unwrap();
        assert!(vault
            .password_key
            .open(old.as_ref(), vault.id.as_bytes(), INVALID_PASSWORD)
            .is_err());
        assert_eq!(cookies::export_os_crypt_key(&new_data).unwrap(), key);
    }
}
