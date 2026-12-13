use anyhow::{Context, Result};
use std::fs;
use std::path::{Path, PathBuf};

const BUNDLED_FILES: &[(&str, &[u8])] = &[
    ("index.js", include_bytes!("../../mcp/index.js")),
    ("package.json", include_bytes!("../../mcp/package.json")),
    (
        "package-lock.json",
        include_bytes!("../../mcp/package-lock.json"),
    ),
    ("README.md", include_bytes!("../../mcp/README.md")),
];
const MCP_STAGE_DIR: &str = ".mcp.stage";
const MCP_ROLLBACK_DIR: &str = ".mcp.rollback";
static MCP_INSTALL_LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();

fn mcp_install_lock() -> &'static tokio::sync::Mutex<()> {
    MCP_INSTALL_LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RollbackRecoveryAction {
    RemoveRollback,
    RestoreRollback,
}

/// Install the MCP source and dependency lock shipped with this launcher.
pub async fn install_mcp() -> Result<PathBuf> {
    let _install_guard = mcp_install_lock().lock().await;
    let dest = crate::store::config_root()?.join("mcp");
    let parent = dest
        .parent()
        .context("MCP destination has no parent directory")?;
    fs::create_dir_all(parent)?;

    let staging = parent.join(MCP_STAGE_DIR);
    let rollback = parent.join(MCP_ROLLBACK_DIR);
    recover_interrupted_mcp_swap(&dest, &rollback)?;
    remove_directory_if_exists(&staging)?;
    fs::create_dir_all(&staging)?;

    let result = (|| {
        for (name, contents) in BUNDLED_FILES {
            fs::write(staging.join(name), contents)?;
        }
        publish_mcp_transactionally(&staging, &dest, &rollback)?;
        Ok(dest)
    })();
    if result.is_err() {
        let _ = remove_directory_if_exists(&staging);
    }
    result
}

fn validate_mcp_tree(root: &Path) -> Result<()> {
    for required in ["index.js", "package.json"] {
        let path = root.join(required);
        let metadata = fs::metadata(&path)
            .with_context(|| format!("staged MCP bundle is missing {required}"))?;
        if !metadata.is_file() || metadata.len() == 0 {
            anyhow::bail!(
                "staged MCP bundle file is empty or invalid: {}",
                path.display()
            );
        }
    }
    Ok(())
}

fn recover_interrupted_mcp_swap(live: &Path, rollback: &Path) -> Result<()> {
    if !rollback.exists() {
        return Ok(());
    }
    match rollback_recovery_action(
        validate_mcp_tree(live).is_ok(),
        validate_mcp_tree(rollback).is_ok(),
    )? {
        RollbackRecoveryAction::RemoveRollback => remove_directory_if_exists(rollback),
        RollbackRecoveryAction::RestoreRollback => {
            remove_directory_if_exists(live)?;
            fs::rename(rollback, live)
                .with_context(|| format!("restore previous MCP bundle from {}", rollback.display()))
        }
    }
}

fn publish_mcp_transactionally(staged: &Path, live: &Path, rollback: &Path) -> Result<()> {
    validate_mcp_tree(staged)?;
    anyhow::ensure!(
        staged.join("package-lock.json").is_file(),
        "staged MCP bundle has no dependency lock"
    );
    if rollback.exists() {
        anyhow::bail!(
            "MCP rollback directory still exists: {}",
            rollback.display()
        );
    }
    let had_live = live.exists();
    if had_live {
        fs::rename(live, rollback)
            .with_context(|| format!("move current MCP bundle {} to rollback", live.display()))?;
    }
    if let Err(error) = fs::rename(staged, live) {
        if had_live {
            if let Err(restore_error) = fs::rename(rollback, live) {
                return Err(anyhow::anyhow!(
                    "failed to publish staged MCP bundle {}: {error}; restoring the previous MCP bundle also failed: {restore_error}",
                    live.display()
                ));
            }
        }
        return Err(error).with_context(|| format!("publish staged MCP bundle {}", live.display()));
    }
    if rollback.exists() {
        if let Err(error) = remove_directory_if_exists(rollback) {
            eprintln!(
                "[mcp] installed successfully but could not remove rollback {}: {error}",
                rollback.display()
            );
        }
    }
    Ok(())
}

fn rollback_recovery_action(
    live_is_valid: bool,
    rollback_is_valid: bool,
) -> Result<RollbackRecoveryAction> {
    if live_is_valid {
        return Ok(RollbackRecoveryAction::RemoveRollback);
    }
    if rollback_is_valid {
        return Ok(RollbackRecoveryAction::RestoreRollback);
    }
    anyhow::bail!(
        "MCP live bundle and rollback are both incomplete; preserving both for manual recovery"
    )
}

fn remove_directory_if_exists(path: &Path) -> Result<()> {
    if path.exists() {
        fs::remove_dir_all(path).with_context(|| format!("remove directory {}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn installs_bundled_source_and_dependency_lock() {
        let store = crate::store::TestStore::new();
        let path = install_mcp().await.unwrap();
        assert_eq!(path, store.root.join("mcp"));
        for (name, contents) in BUNDLED_FILES {
            assert_eq!(fs::read(path.join(name)).unwrap(), *contents);
        }
        assert_eq!(install_mcp().await.unwrap(), path);
        assert!(!store.root.join(MCP_ROLLBACK_DIR).exists());
    }

    #[test]
    fn rollback_recovery_never_discards_a_valid_rollback_for_an_invalid_live_tree() {
        assert_eq!(
            rollback_recovery_action(true, true).unwrap(),
            RollbackRecoveryAction::RemoveRollback
        );
        assert_eq!(
            rollback_recovery_action(false, true).unwrap(),
            RollbackRecoveryAction::RestoreRollback
        );
        assert!(rollback_recovery_action(false, false).is_err());
    }
}
