// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Krishna <https://github.com/thekodeking/quarry>

//! Saved connection profiles: JSON in ~/.config/quarry, passwords in the OS keychain.

use crate::state::ConnectionProfile;
use std::path::PathBuf;

const KEYCHAIN_SERVICE: &str = "quarry";
/// macOS: one keychain item holds every password (id -> secret), so the Keychain asks once per
/// launch rather than once per connection. Windows and Linux don't prompt per item, and Windows
/// caps a credential at 2560 bytes, so there each connection keeps its own item.
const USE_VAULT: bool = cfg!(target_os = "macos");
const VAULT_ACCOUNT: &str = "vault";
const MASTER_KEY_ACCOUNT: &str = "master-key";

type Vault = std::collections::HashMap<String, String>;

/// The vault, read from the encrypted file on unlock and kept for the rest of the launch
static VAULT: std::sync::Mutex<Option<Vault>> = std::sync::Mutex::new(None);
/// Master key + salt held in memory for the current session once unlocked
static MASTER_KEY: std::sync::Mutex<Option<([u8; 32], [u8; 16])>> = std::sync::Mutex::new(None);

const VAULT_MAGIC: &[u8; 5] = b"QRYV1";

fn vault_file_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join("vault.enc"))
}

pub fn has_vault_file() -> bool {
    vault_file_path().is_some_and(|p| p.exists())
}

pub fn is_vault_unlocked() -> bool {
    MASTER_KEY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some()
}

fn derive_master_key(password: &str, salt: &[u8; 16]) -> [u8; 32] {
    let mut key = [0u8; 32];
    let _ = argon2::Argon2::default().hash_password_into(password.as_bytes(), salt, &mut key);
    key
}

fn xor_keystream(key: &[u8; 32], nonce: &[u8; 16], data: &[u8]) -> Vec<u8> {
    use sha2::{Digest, Sha256};
    let mut out = Vec::with_capacity(data.len());
    for (block_idx, chunk) in data.chunks(32).enumerate() {
        let mut h = Sha256::new();
        h.update(key);
        h.update(nonce);
        h.update((block_idx as u64).to_le_bytes());
        let pad = h.finalize();
        for (b, k) in chunk.iter().zip(pad.iter()) {
            out.push(b ^ k);
        }
    }
    out
}

fn vault_mac(key: &[u8; 32], nonce: &[u8; 16], ciphertext: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(b"quarry-vault-mac-v1:");
    h.update(key);
    h.update(nonce);
    h.update(ciphertext);
    h.finalize().into()
}

pub fn unlock_vault(password: &str) -> Result<(), String> {
    let path = vault_file_path().ok_or("no home directory")?;
    let raw = std::fs::read(&path).map_err(|e| e.to_string())?;
    // Format: VAULT_MAGIC (5) + salt (16) + nonce (16) + tag (32) + ciphertext
    if raw.len() < 5 + 16 + 16 + 32 || &raw[..5] != VAULT_MAGIC {
        return Err("Unrecognized vault format".into());
    }
    let salt: [u8; 16] = raw[5..21].try_into().unwrap();
    let nonce: [u8; 16] = raw[21..37].try_into().unwrap();
    let tag: [u8; 32] = raw[37..69].try_into().unwrap();
    let ciphertext = &raw[69..];

    let key = derive_master_key(password, &salt);
    if vault_mac(&key, &nonce, ciphertext) != tag {
        return Err("Incorrect master password".into());
    }
    let plain = xor_keystream(&key, &nonce, ciphertext);
    let vault: Vault = serde_json::from_slice(&plain).map_err(|e| e.to_string())?;

    *MASTER_KEY.lock().unwrap_or_else(|e| e.into_inner()) = Some((key, salt));
    let mut vault = vault;
    migrate_keychain_vault(&mut vault)?;
    *VAULT.lock().unwrap_or_else(|e| e.into_inner()) = Some(vault);
    if let Ok(entry) = keyring::Entry::new(KEYCHAIN_SERVICE, MASTER_KEY_ACCOUNT) {
        let _ = entry.set_password(password);
    }
    Ok(())
}

pub fn setup_master_password(password: &str) -> Result<(), String> {
    if password.is_empty() {
        return Err("Master password cannot be empty".into());
    }
    let salt = *uuid::Uuid::new_v4().as_bytes();
    let key = derive_master_key(password, &salt);
    *MASTER_KEY.lock().unwrap_or_else(|e| e.into_inner()) = Some((key, salt));
    let mut guard = VAULT.lock().unwrap_or_else(|e| e.into_inner());
    let vault = guard.get_or_insert_with(Vault::default);
    migrate_keychain_vault(vault)?;
    save_vault_file(vault)?;
    drop(guard);
    if let Ok(entry) = keyring::Entry::new(KEYCHAIN_SERVICE, MASTER_KEY_ACCOUNT) {
        let _ = entry.set_password(password);
    }
    Ok(())
}

/// macOS kept every password in one keychain item before vault.enc existed: fold any it still
/// holds into the vault (vault wins on conflicts), write the file, then drop the old item so it
/// isn't read (and prompted for) again. Elsewhere that item is still the live store.
fn migrate_keychain_vault(vault: &mut Vault) -> Result<(), String> {
    if !USE_VAULT {
        return Ok(());
    }
    let Ok(entry) = keyring::Entry::new(KEYCHAIN_SERVICE, VAULT_ACCOUNT) else {
        return Ok(());
    };
    let Ok(json) = entry.get_password() else {
        return Ok(());
    };
    let old: Vault = serde_json::from_str(&json).unwrap_or_default();
    for (id, secret) in old {
        vault.entry(id).or_insert(secret);
    }
    save_vault_file(vault)?;
    let _ = entry.delete_credential();
    Ok(())
}

/// Attempts to unlock the vault using the master key stored in the OS keystore.
pub fn try_auto_unlock_vault() -> bool {
    if is_vault_unlocked() {
        return true;
    }
    if !has_vault_file() {
        return false;
    }
    if let Ok(entry) = keyring::Entry::new(KEYCHAIN_SERVICE, MASTER_KEY_ACCOUNT) {
        if let Ok(pw) = entry.get_password() {
            return unlock_vault(&pw).is_ok();
        }
    }
    false
}

/// Deletes the encrypted vault file and keystore master key so the user can set a new one.
pub fn reset_vault() {
    if let Some(p) = vault_file_path() {
        let _ = std::fs::remove_file(p);
    }
    if let Ok(entry) = keyring::Entry::new(KEYCHAIN_SERVICE, MASTER_KEY_ACCOUNT) {
        let _ = entry.delete_credential();
    }
    *MASTER_KEY.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *VAULT.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

fn save_vault_file(vault: &Vault) -> Result<(), String> {
    let (key, salt) = MASTER_KEY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .ok_or_else(|| "Master password required to save credentials".to_string())?;
    let path = vault_file_path().ok_or("no home directory")?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let plain = serde_json::to_vec(vault).map_err(|e| e.to_string())?;
    let nonce = *uuid::Uuid::new_v4().as_bytes();
    let ciphertext = xor_keystream(&key, &nonce, &plain);
    let tag = vault_mac(&key, &nonce, &ciphertext);

    let mut out = Vec::with_capacity(5 + 16 + 16 + 32 + ciphertext.len());
    out.extend_from_slice(VAULT_MAGIC);
    out.extend_from_slice(&salt);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&tag);
    out.extend_from_slice(&ciphertext);
    std::fs::write(&path, out).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn load_vault_checked() -> Result<Vault, String> {
    if has_vault_file() && !is_vault_unlocked() {
        return Err("Vault is locked — enter your master password".into());
    }
    #[cfg(not(target_os = "macos"))]
    if let Ok(entry) = keyring::Entry::new(KEYCHAIN_SERVICE, VAULT_ACCOUNT) {
        if let Ok(s) = entry.get_password() {
            let v: Vault = serde_json::from_str(&s).unwrap_or_default();
            if !v.is_empty() {
                return Ok(v);
            }
        }
    }
    Ok(Vault::default())
}

fn with_vault<R>(f: impl FnOnce(&mut Vault) -> R) -> R {
    let mut guard = VAULT.lock().unwrap_or_else(|e| e.into_inner());
    let vault = guard.get_or_insert_with(|| load_vault_checked().unwrap_or_default());
    f(vault)
}

fn try_with_vault<R>(f: impl FnOnce(&mut Vault) -> R) -> Result<R, String> {
    let mut guard = VAULT.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        // Do not cache a denied/failed Keychain read so subsequent Connect clicks can re-prompt.
        let loaded = load_vault_checked()?;
        *guard = Some(loaded);
    }
    Ok(f(guard.as_mut().unwrap()))
}

fn store_vault(vault: &Vault) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    save_vault_file(vault)?;
    #[cfg(not(target_os = "macos"))]
    {
        if has_vault_file() {
            save_vault_file(vault)?;
        }
        if let Ok(json) = serde_json::to_string(vault) {
            if let Ok(entry) = keyring::Entry::new(KEYCHAIN_SERVICE, VAULT_ACCOUNT) {
                let _ = entry.set_password(&json);
            }
        }
    }
    Ok(())
}

/// One item per connection: Windows and Linux, and macOS secrets saved before the vault
fn legacy_secret(id: &str) -> Option<String> {
    keyring::Entry::new(KEYCHAIN_SERVICE, id)
        .and_then(|e| e.get_password())
        .ok()
}

fn delete_legacy_secret(id: &str) {
    if let Ok(entry) = keyring::Entry::new(KEYCHAIN_SERVICE, id) {
        let _ = entry.delete_credential(); // nothing stored is fine
    }
}

/// `~/.config/quarry` (or `$XDG_CONFIG_HOME/quarry`); `%APPDATA%\quarry` on Windows
pub fn config_dir() -> Option<PathBuf> {
    static DIR: std::sync::LazyLock<Option<PathBuf>> = std::sync::LazyLock::new(|| {
        let unix_style = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::home_dir().map(|h| h.join(".config")))
            .map(|b| b.join("quarry"));
        if !cfg!(windows) {
            return unix_style;
        }
        let dir = std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("quarry"));
        // Early Windows builds wrote to %USERPROFILE%\.config\quarry: move it over once
        if let (Some(old), Some(new)) = (&unix_style, &dir) {
            if old.is_dir() && !new.exists() {
                if let Err(e) = std::fs::rename(old, new) {
                    tracing::warn!("couldn't move config from {}: {e}", old.display());
                    return unix_style;
                }
            }
        }
        dir.or(unix_style)
    });
    DIR.clone()
}

fn config_path() -> Option<PathBuf> {
    Some(config_dir()?.join("connections.json"))
}

pub fn load() -> Vec<ConnectionProfile> {
    let mut profiles: Vec<ConnectionProfile> = config_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    if fix_default_names(&mut profiles) {
        let _ = save(&profiles);
    }
    profiles
}

/// The add-connection form used to pre-fill "Local SQLite", so non-SQLite connections were saved under that name.
/// Renames them to their address. Returns whether anything changed.
fn fix_default_names(profiles: &mut [ConnectionProfile]) -> bool {
    let mut changed = false;
    for p in profiles
        .iter_mut()
        .filter(|p| p.name == "Local SQLite" && p.driver != "sqlite")
    {
        p.name = display_address(p);
        changed = true;
    }
    changed
}

/// Writes every persistable profile. Passwords move to the keychain and never touch the file (C6).
pub fn save(profiles: &[ConnectionProfile]) -> Result<(), String> {
    let mut stored = Vec::new();
    let mut secrets = Vec::new();
    for p in profiles {
        let Some(driver) = p.driver() else {
            stored.push(p.clone()); // a driver this build lacks: keep the profile as it was
            continue;
        };
        if driver.is_ephemeral(&p.path_or_url) {
            continue;
        }
        let (path_or_url, secret) = driver.take_secret(&p.path_or_url);
        if let Some(secret) = secret {
            secrets.push((p.id.clone(), secret));
        }
        if let Some(ssh) = &p.ssh {
            if let Some(ssh_secret) = &ssh.secret {
                if !ssh_secret.is_empty() {
                    secrets.push((format!("{}:ssh", p.id), ssh_secret.clone()));
                }
            }
        }
        stored.push(ConnectionProfile {
            path_or_url,
            ..p.clone()
        });
    }
    if !USE_VAULT {
        for (id, secret) in &secrets {
            keyring::Entry::new(KEYCHAIN_SERVICE, id)
                .and_then(|e| e.set_password(secret))
                .map_err(|e| format!("keychain: {e}"))?;
        }
    }
    // Write the keychain only when a password actually changed: each write can prompt
    if USE_VAULT && !secrets.is_empty() {
        with_vault(|vault| {
            let mut changed = false;
            for (id, secret) in secrets {
                if vault.get(&id) != Some(&secret) {
                    vault.insert(id, secret);
                    changed = true;
                }
            }
            if changed {
                store_vault(vault)
            } else {
                Ok(())
            }
        })?;
    }
    let path = config_path().ok_or("no home directory")?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let json = serde_json::to_string_pretty(&stored).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| e.to_string())?;
        file.write_all(json.as_bytes()).map_err(|e| e.to_string())?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(&path, json).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Where a connection points, without user or password (the driver decides the form)
pub fn display_address(p: &ConnectionProfile) -> String {
    p.driver().map_or_else(
        || p.path_or_url.clone(),
        |d| d.display_address(&p.path_or_url),
    )
}

pub fn forget_secret(id: &str) {
    let ssh_key = format!("{id}:ssh");
    if !USE_VAULT {
        delete_legacy_secret(id);
        delete_legacy_secret(&ssh_key);
        return;
    }
    with_vault(|vault| {
        let mut changed = false;
        if vault.remove(id).is_some() {
            changed = true;
        }
        if vault.remove(&ssh_key).is_some() {
            changed = true;
        }
        if changed {
            let _ = store_vault(vault);
        }
    });
    delete_legacy_secret(id);
    delete_legacy_secret(&ssh_key);
}

pub fn ssh_secret(id: &str) -> Option<String> {
    let key = format!("{id}:ssh");
    if !USE_VAULT {
        legacy_secret(&key)
    } else {
        with_vault(|vault| vault.get(&key).cloned().or_else(|| legacy_secret(&key)))
    }
}

/// Returns the connection string with its keychain password restored (if one is stored).
/// Exports connection profiles as sanitized JSON (passwords stripped) for sharing.
#[allow(dead_code)]
pub fn export_sanitized_profiles(profiles: &[ConnectionProfile]) -> Result<String, String> {
    let sanitized: Vec<ConnectionProfile> = profiles
        .iter()
        .map(|p| {
            let mut copy = p.clone();
            if let Some(driver) = copy.driver() {
                copy.path_or_url = driver.take_secret(&copy.path_or_url).0;
            }
            copy
        })
        .collect();
    serde_json::to_string_pretty(&sanitized).map_err(|e| e.to_string())
}

/// Imports connection profiles from sanitized JSON, assigning fresh IDs and stripping any secrets.
#[allow(dead_code)]
pub fn import_sanitized_profiles(json: &str) -> Result<Vec<ConnectionProfile>, String> {
    let mut profiles: Vec<ConnectionProfile> =
        serde_json::from_str(json).map_err(|e| e.to_string())?;
    for p in &mut profiles {
        p.id = uuid::Uuid::new_v4().to_string();
        if let Some(driver) = p.driver() {
            p.path_or_url = driver.take_secret(&p.path_or_url).0;
        }
    }
    Ok(profiles)
}

#[allow(dead_code)]
pub fn with_secret(profile: &ConnectionProfile) -> String {
    try_with_secret(profile).unwrap_or_else(|_| profile.path_or_url.clone())
}

pub fn try_with_secret(profile: &ConnectionProfile) -> Result<String, String> {
    let Some(driver) = profile.driver() else {
        return Ok(profile.path_or_url.clone());
    };
    if driver.take_secret(&profile.path_or_url).1.is_some() {
        return Ok(profile.path_or_url.clone());
    }
    let secret = if !USE_VAULT {
        legacy_secret(&profile.id)
    } else {
        try_with_vault(|vault| {
            if let Some(s) = vault.get(&profile.id) {
                return Some(s.clone());
            }
            let s = legacy_secret(&profile.id)?;
            vault.insert(profile.id.clone(), s.clone());
            if store_vault(vault).is_ok() {
                delete_legacy_secret(&profile.id);
            }
            Some(s)
        })?
    };
    Ok(match secret {
        Some(secret) => driver.put_secret(&profile.path_or_url, &secret),
        None => profile.path_or_url.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::display_address;
    use crate::state::{ConnectionProfile, Environment};

    fn p(name: &str, driver: &str, url: &str) -> ConnectionProfile {
        ConnectionProfile {
            id: "x".into(),
            name: name.into(),
            driver: driver.into(),
            path_or_url: url.into(),
            env: Environment::Local,
            read_only: false,
            ssh: None,
            statement_timeout_secs: None,
            ssl: None,
        }
    }

    #[test]
    fn shows_where_a_connection_points() {
        assert_eq!(
            display_address(&p(
                "n",
                "postgres",
                "postgres://me:secret@localhost:5432/app?sslmode=disable"
            )),
            "localhost:5432/app"
        );
        assert_eq!(
            display_address(&p("n", "sqlite", "/tmp/data/app.db")),
            "app.db"
        );
    }

    #[test]
    fn renames_connections_saved_under_the_old_default() {
        let mut list = vec![
            p(
                "Local SQLite",
                "postgres",
                "postgres://postgres@localhost:5432/postgres",
            ),
            p("Local SQLite", "sqlite", "/tmp/a.db"),
        ];
        assert!(super::fix_default_names(&mut list));
        assert_eq!(
            (list[0].name.as_str(), list[1].name.as_str()),
            ("localhost:5432/postgres", "Local SQLite")
        );
        assert!(!super::fix_default_names(&mut list));
    }

    #[test]
    fn reads_profiles_saved_before_drivers() {
        let old = r#"[{"id":"a","name":"n","kind":"SqliteMemory","path_or_url":":memory:","env":"Local","read_only":false},
                      {"id":"b","name":"n","kind":"Postgres","path_or_url":"postgres://h/db","env":"Local","read_only":false}]"#;
        let list: Vec<ConnectionProfile> = serde_json::from_str(old).unwrap();
        assert_eq!(
            (list[0].driver.as_str(), list[1].driver.as_str()),
            ("sqlite", "postgres")
        );
        assert!(serde_json::to_string(&list[1])
            .unwrap()
            .contains(r#""driver":"postgres""#));
    }

    #[test]
    fn export_and_import_sanitized_profiles_strips_secrets_and_assigns_fresh_ids() {
        let profiles = vec![p(
            "prod",
            "postgres",
            "postgres://alice:supersecret@db.internal:5432/app",
        )];
        let json = super::export_sanitized_profiles(&profiles).unwrap();
        assert!(!json.contains("supersecret"));

        let imported = super::import_sanitized_profiles(&json).unwrap();
        assert_eq!(imported.len(), 1);
        assert_eq!(imported[0].name, "prod");
        assert_ne!(imported[0].id, profiles[0].id);
        assert!(!imported[0].path_or_url.contains("supersecret"));
    }

    #[test]
    fn import_sanitized_profiles_rejects_invalid_json() {
        assert!(super::import_sanitized_profiles("not json").is_err());
    }
}
