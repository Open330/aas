//! Per-profile credential storage.
//!
//! Each profile owns a `0700` home under the profiles dir; file providers keep the credential
//! in that home under the native filename, while **macOS Claude** prefers a profile-scoped
//! Keychain service (derived in [`crate::keychain`]) via the `security` CLI. Large credentials
//! that cannot safely pass through its bounded interactive parser use Claude's owner-only profile
//! file instead. Secret values are sent over stdin, never argv.
//!
//! While the old state directory is still linked (see [`crate::migrate`]), each macOS Claude
//! profile has a second Keychain item named for its old path. Reads take whichever of the two
//! holds the later-expiring token and copy it to the other, writes update both, and removals
//! remove both.

use crate::keychain::{
    claude_keychain_service, credential_fits_security_cli, delete_credential as keychain_delete,
    read_credential_result as keychain_read_result, write_credential as keychain_write,
};
use crate::naming::{profile_credential_path, profile_home};
use crate::store::AccountStore;
use std::fs::OpenOptions;
use std::io;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static SECRET_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);
static SECRET_REMOVE_SEQ: AtomicU64 = AtomicU64::new(0);

/// `AAS_NO_KEYCHAIN=1` keeps Claude credentials out of the macOS Keychain.
///
/// A non-interactive SSH session cannot reach the login Keychain: a GUI login does not unlock it
/// for that session, and securityd will not prompt where there is no UI. The Keychain is therefore
/// not a dependable store on a host reached over SSH — a credential written while it happened to
/// be unlocked becomes unreadable again as soon as it relocks, and `get_secret` (which cannot
/// distinguish "locked" from "absent") reports it as missing. Setting this makes such a host use
/// the profile's owner-only `.credentials.json` instead, which is the store every non-macOS host
/// already uses. Put it in `~/.zshenv`, not `~/.zshrc`: `ssh host '<cmd>'` is non-interactive and
/// never reads the latter.
///
/// This governs the aas-managed profile store only. Where the *native* Claude credential lives is
/// Claude Code's decision, so `switch` is deliberately left alone.
fn keychain_disabled() -> bool {
    std::env::var("AAS_NO_KEYCHAIN")
        .map(|value| !value.is_empty() && value != "0")
        .unwrap_or(false)
}

fn is_mac_claude(provider: &str) -> bool {
    cfg!(target_os = "macos") && !keychain_disabled() && provider.to_lowercase().contains("claude")
}

fn claude_profile_service(provider: &str, name: &str) -> String {
    claude_keychain_service(Some(&profile_home(provider, name)))
}

/// The Keychain item Claude Code uses for this profile when started from the old state path.
///
/// Not gated on `AAS_NO_KEYCHAIN`: that setting keeps *aas's* copy in the profile file, but
/// Claude Code still writes its own item whenever the Keychain is unlocked, and that item is
/// what a session reads first. A locked Keychain just makes these reads fail, which every
/// caller treats as "no item".
fn legacy_profile_service(provider: &str, name: &str) -> Option<String> {
    if !cfg!(target_os = "macos") || !provider.to_lowercase().contains("claude") {
        return None;
    }
    let home = crate::migrate::legacy_profile_home(provider, name)?;
    Some(claude_keychain_service(Some(&home)))
}

/// The Keychain item Claude Code keeps for a profile whose aas copy is in the file store.
///
/// `AAS_NO_KEYCHAIN` does not reach Claude Code: it still writes this item whenever the Keychain is
/// unlocked, and reads it ahead of the file.
fn claude_own_service(provider: &str, name: &str) -> Option<String> {
    (cfg!(target_os = "macos") && keychain_disabled() && provider.to_lowercase().contains("claude"))
        .then(|| claude_profile_service(provider, name))
}

/// Put the sign-in just stored in Claude Code's own item too, if there is one and `replaces` agrees.
/// Left alone, the next session would go on with the replaced login. The rest of the item, such as
/// MCP server logins, is Claude Code's and stays.
fn update_claude_own_item(
    provider: &str,
    name: &str,
    value: &str,
    replaces: impl Fn(&str) -> bool,
) {
    let Some(service) = claude_own_service(provider, name) else {
        return;
    };
    let Ok(Some(item)) = keychain_read_result(&service) else {
        return;
    };
    if !replaces(&item) {
        return;
    }
    let mut document = match serde_json::from_str(&item) {
        Ok(serde_json::Value::Object(document)) => document,
        _ => Default::default(),
    };
    let sign_in = claude_sign_in(value);
    let has_login = sign_in.is_some();
    match sign_in {
        Some(sign_in) => document.insert("claudeAiOauth".into(), sign_in),
        // A long-lived token reaches Claude Code through the environment instead.
        None => document.remove("claudeAiOauth"),
    };
    if !document.is_empty() {
        let updated = serde_json::Value::Object(document).to_string();
        if updated == item
            || (credential_fits_security_cli(&updated)
                && keychain_write(&service, &updated).is_ok())
        {
            return;
        }
        // Claude Code reads the profile file when it has no item, so the rest goes there.
        if has_login && write_secret_file(provider, name, &updated).is_err() {
            return;
        }
    }
    let _ = keychain_delete(&service);
}

/// Whether Claude Code's own item could not be looked at, as in an SSH session while the Keychain is
/// locked. A login stored meanwhile does not reach the sessions that can read the item.
pub fn claude_own_item_is_unreadable(provider: &str, name: &str) -> bool {
    claude_own_service(provider, name)
        .is_some_and(|service| keychain_read_result(&service).is_err())
}

/// Delete Claude Code's own item for a profile whose aas copy is in the file store.
pub fn delete_claude_own_item(provider: &str, name: &str) -> io::Result<()> {
    match claude_own_service(provider, name) {
        Some(service) => keychain_delete(&service),
        None => Ok(()),
    }
}

/// The `claudeAiOauth` part of a Claude credential document.
fn claude_sign_in(raw: &str) -> Option<serde_json::Value> {
    let mut document: serde_json::Value = serde_json::from_str(raw).ok()?;
    document
        .get_mut("claudeAiOauth")
        .map(serde_json::Value::take)
        .filter(serde_json::Value::is_object)
}

/// `claudeAiOauth.expiresAt` (epoch ms) of a stored Claude credential.
fn claude_expiry(raw: &str) -> Option<i64> {
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    value.get("claudeAiOauth")?.get("expiresAt")?.as_i64()
}

/// Copy the old-path Keychain item to the current name when the current one is missing.
/// Returns whether anything was copied.
pub fn adopt_legacy_keychain_item(provider: &str, name: &str) -> bool {
    let Some(legacy) = legacy_profile_service(provider, name) else {
        return false;
    };
    let service = claude_profile_service(provider, name);
    if !matches!(keychain_read_result(&service), Ok(None)) {
        return false;
    }
    match keychain_read_result(&legacy) {
        Ok(Some(raw)) => keychain_write(&service, &raw).is_ok(),
        _ => false,
    }
}

/// Delete the old-path Keychain item, first adopting it if the current name has none.
/// Returns whether an item was deleted.
pub fn remove_legacy_keychain_item(provider: &str, name: &str) -> bool {
    let Some(legacy) = legacy_profile_service(provider, name) else {
        return false;
    };
    adopt_legacy_keychain_item(provider, name);
    if !matches!(keychain_read_result(&legacy), Ok(Some(_))) {
        return false;
    }
    keychain_delete(&legacy).is_ok()
}

/// Reconcile the current item with its old-path twin and return the credential to use.
/// Best effort: a twin that cannot be read or written is ignored.
fn reconcile_legacy(provider: &str, name: &str, current: Option<String>) -> Option<String> {
    let Some(legacy) = legacy_profile_service(provider, name) else {
        return current;
    };
    let Ok(Some(old)) = keychain_read_result(&legacy) else {
        return current;
    };
    let service = claude_profile_service(provider, name);
    match current {
        // A credential too large for the Keychain lives in the profile file; the old item is
        // then older than that file, not a replacement for it.
        None if profile_credential_path(provider, name).is_file() => None,
        None => {
            let _ = keychain_write(&service, &old);
            Some(old)
        }
        Some(cur) if cur == old => Some(cur),
        Some(cur) => {
            if claude_expiry(&old) > claude_expiry(&cur) {
                // A session started from the old path refreshed the token.
                let _ = keychain_write(&service, &old);
                Some(old)
            } else {
                let _ = keychain_write(&legacy, &cur);
                Some(cur)
            }
        }
    }
}

/// Keep Claude Code's own items for the old and new path in step, for a profile whose aas copy
/// lives in the file store: the later-expiring token wins both. Before the move a session read
/// the old item ahead of the file, so a missing new item is filled from it.
fn sync_claude_items(provider: &str, name: &str) {
    let Some(legacy) = legacy_profile_service(provider, name) else {
        return;
    };
    let Ok(Some(old)) = keychain_read_result(&legacy) else {
        return;
    };
    let service = claude_profile_service(provider, name);
    match keychain_read_result(&service) {
        Ok(None) => {
            let _ = keychain_write(&service, &old);
        }
        Ok(Some(cur)) if cur != old => {
            if claude_expiry(&old) > claude_expiry(&cur) {
                let _ = keychain_write(&service, &old);
            } else {
                let _ = keychain_write(&legacy, &cur);
            }
        }
        _ => {}
    }
}

/// Keep the old-path item, when one exists, in step with a value just written.
fn mirror_to_legacy(provider: &str, name: &str, value: &str) {
    if let Some(legacy) = legacy_profile_service(provider, name) {
        if matches!(keychain_read_result(&legacy), Ok(Some(ref old)) if old != value) {
            // A value the Keychain cannot hold went to the profile file; drop the old item
            // rather than leave a stale token next to it.
            if !credential_fits_security_cli(value) || keychain_write(&legacy, value).is_err() {
                let _ = keychain_delete(&legacy);
            }
        }
    }
}

fn delete_legacy(provider: &str, name: &str) {
    if let Some(legacy) = legacy_profile_service(provider, name) {
        let _ = keychain_delete(&legacy);
    }
}

// ---- public API ----

pub fn set_secret(provider: &str, name: &str, value: &str) -> io::Result<()> {
    let known = holds_sign_in(provider, name, value);
    set_secret_inner(provider, name, value)?;
    StoredSecret {
        provider,
        name,
        value,
        known,
    }
    .commit();
    Ok(())
}

/// Whether the file store of a profile with a Claude Code item of its own has this sign-in already.
fn holds_sign_in(provider: &str, name: &str, value: &str) -> bool {
    claude_own_service(provider, name)
        .and_then(|_| std::fs::read_to_string(profile_credential_path(provider, name)).ok())
        .and_then(|file| claude_sign_in(&file))
        .is_some_and(|held| claude_sign_in(value) == Some(held))
}

/// A credential aas has stored but Claude Code's own items do not have yet. They may hold a login
/// that a session renewed and nothing else has, so they change only once nothing can fail any more.
#[must_use = "Claude Code's own items follow on `commit`"]
pub struct StoredSecret<'a> {
    provider: &'a str,
    name: &'a str,
    value: &'a str,
    known: bool,
}

impl StoredSecret<'_> {
    pub fn commit(self) {
        let Self {
            provider,
            name,
            value,
            known,
        } = self;
        mirror_to_legacy(provider, name, value);
        // Storing a login aas already had must not put back one that a session has renewed since.
        update_claude_own_item(provider, name, value, |item| {
            !(known && claude_expiry(item) > claude_expiry(value))
        });
    }
}

/// Undo a store that was not committed. What `commit` would have changed is left alone.
pub fn restore_secret(provider: &str, name: &str, previous: Option<&str>) -> io::Result<()> {
    match previous {
        Some(raw) => set_secret_inner(provider, name, raw),
        None => {
            if is_mac_claude(provider) {
                keychain_delete(&claude_profile_service(provider, name))?;
            }
            remove_file_if_exists(&profile_credential_path(provider, name))
        }
    }
}

/// Store the renewed form of `used`. Claude Code's own item follows only while it holds the login
/// that was renewed: someone may have signed in to another one inside a session.
pub fn set_renewed_secret(provider: &str, name: &str, used: &str, value: &str) -> io::Result<()> {
    set_secret_inner(provider, name, value)?;
    mirror_to_legacy(provider, name, value);
    let refresh_token = |raw: &str| {
        claude_sign_in(raw).and_then(|sign_in| Some(sign_in.get("refreshToken")?.clone()))
    };
    update_claude_own_item(provider, name, value, |item| {
        let current = refresh_token(item);
        current.is_some() && current == refresh_token(used)
    });
    Ok(())
}

fn set_secret_inner(provider: &str, name: &str, value: &str) -> io::Result<()> {
    validate_storage_key(provider, name)?;
    if is_mac_claude(provider) {
        let service = claude_profile_service(provider, name);
        let file = profile_credential_path(provider, name);
        let keychain_value = keychain_read_result(&service)?;

        // Native Claude login has already written this exact profile credential, either to its
        // scoped Keychain item or (on newer/headless setups) to `.credentials.json`. Avoid an
        // unnecessary rewrite after `aas login`; it can change ACL ownership and large OAuth JSON
        // exceeds the `security -i` parser limit.
        if keychain_value.as_deref() == Some(value) {
            remove_file_if_exists(&file)?;
            return Ok(());
        }
        let file_matches = std::fs::read_to_string(&file)
            .map(|current| current == value)
            .unwrap_or(false);
        if keychain_value.is_none() && file_matches {
            return Ok(());
        }

        if !credential_fits_security_cli(value) {
            // Claude reads this owner-only fallback whenever the scoped Keychain entry is absent.
            // Write first, then remove any stale entry so readers never observe no credential.
            let before = std::fs::read_to_string(&file).ok();
            write_secret_file(provider, name, value)?;
            if let Err(error) = keychain_delete(&service) {
                match keychain_read_result(&service) {
                    // Interrupted, the tool can have deleted it all the same.
                    Ok(None) => return Ok(()),
                    Ok(Some(_)) => {
                        let _ = match before {
                            Some(raw) => write_secret_file(provider, name, &raw),
                            None => remove_file_if_exists(&file),
                        };
                    }
                    // The file can be the only copy.
                    Err(_) => {}
                }
                return Err(error);
            }
            return Ok(());
        }

        keychain_write(&service, value)?;
        remove_file_if_exists(&file)?;
        return Ok(());
    }
    write_secret_file(provider, name, value)
}

/// Write the credential straight to the profile-home file, bypassing the keychain. Import
/// fallback for when the OS keychain isn't writable — e.g. a non-interactive SSH session, where
/// macOS keeps the login keychain locked. `get_secret` reads this file when the keychain has no
/// entry, so the credential stays usable.
pub fn set_secret_file(provider: &str, name: &str, value: &str) -> io::Result<()> {
    validate_storage_key(provider, name)?;
    write_secret_file(provider, name, value)
}

/// Import-only fallback. A profile file is safe only when Keychain explicitly reports that no
/// item exists; a locked/unavailable Keychain may contain a stale value that would win later.
pub fn set_secret_with_safe_fallback<'a>(
    provider: &'a str,
    name: &'a str,
    value: &'a str,
) -> io::Result<StoredSecret<'a>> {
    let stored = StoredSecret {
        provider,
        name,
        value,
        known: holds_sign_in(provider, name, value),
    };
    match set_secret_inner(provider, name, value) {
        Ok(()) => Ok(stored),
        Err(primary) if is_mac_claude(provider) => {
            let service = claude_profile_service(provider, name);
            match keychain_read_result(&service) {
                Ok(None) => set_secret_file(provider, name, value).map(|()| stored),
                Ok(Some(_)) => Err(io::Error::other(format!(
                    "{primary}; refusing file fallback because an existing Keychain credential would take precedence"
                ))),
                Err(read_error) => Err(io::Error::other(format!(
                    "{primary}; refusing file fallback because Keychain state could not be verified: {read_error}"
                ))),
            }
        }
        Err(primary) => Err(primary),
    }
}

fn write_secret_file(provider: &str, name: &str, value: &str) -> io::Result<()> {
    let p = profile_credential_path(provider, name);
    write_restricted_file(&p, value)
}

/// Atomically replace a credential/config file with owner-only permissions.
pub fn write_restricted_file(path: &Path, value: &str) -> io::Result<()> {
    write_restricted_bytes(path, value.as_bytes())
}

/// Atomically replace a binary credential/config file with owner-only permissions.
pub fn write_restricted_bytes(path: &Path, value: &[u8]) -> io::Result<()> {
    write_restricted_bytes_inner(path, value, true)
}

/// Write an explicit user-selected output without changing permissions on its existing parent
/// directory (which may be shared, such as `/tmp`). Newly created parents remain owner-only.
pub fn write_private_output(path: &Path, value: &[u8]) -> io::Result<()> {
    write_restricted_bytes_inner(path, value, false)
}

/// Create a new owner-only output without following symlinks or overwriting an existing path.
/// The final path is mode 0600 from its first byte, closing the permission and TOCTOU windows used
/// by portable credential exports.
pub fn write_private_new(path: &Path, value: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("output path has no parent directory"))?;
    // A bare file name has an empty one, which is the current directory.
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let parent_existed = parent.exists();
    std::fs::create_dir_all(parent)?;
    if !parent_existed {
        set_0700(parent)?;
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut created = false;
    let result = (|| -> io::Result<()> {
        let mut file = options.open(path)?;
        created = true;
        file.write_all(value)?;
        file.sync_all()?;
        set_0600(path)?;
        crate::store::sync_dir(parent)
    })();
    if result.is_err() && created {
        let _ = std::fs::remove_file(path);
    }
    result
}

fn write_restricted_bytes_inner(
    path: &Path,
    value: &[u8],
    protect_existing_parent: bool,
) -> io::Result<()> {
    let home = path
        .parent()
        .ok_or_else(|| io::Error::other("credential path has no parent directory"))?;
    let parent_existed = home.exists();
    std::fs::create_dir_all(home)?;
    if protect_existing_parent || !parent_existed {
        set_0700(home)?;
    }
    let p = path;
    let seq = SECRET_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = p
        .file_name()
        .and_then(|v| v.to_str())
        .unwrap_or("credential");
    let tmp = home.join(format!(".{file_name}.{}.{}.tmp", std::process::id(), seq));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let result = (|| -> io::Result<()> {
        let mut file = options.open(&tmp)?;
        file.write_all(value)?;
        file.sync_all()?;
        crate::store::atomic_replace(&tmp, p)?;
        set_0600(p)?;
        crate::store::sync_dir(home)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn validate_storage_key(provider: &str, name: &str) -> io::Result<()> {
    AccountStore::open_default()
        .validate_account_identity(provider, name)
        .map_err(|e| io::Error::other(e.to_string()))
}

fn remove_file_if_exists(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn remove_dir_if_exists(path: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn path_exists(path: &Path) -> io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn already_exists(provider: &str, name: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("Credential destination already exists for {provider}/{name}"),
    )
}

fn rollback_keychain(provider: &str, from: &str, to: &str, raw: &str) {
    let _ = keychain_write(&claude_profile_service(provider, from), raw);
    let _ = keychain_delete(&claude_profile_service(provider, to));
}

pub fn rename_secret(provider: &str, old_name: &str, new_name: &str) -> io::Result<()> {
    validate_storage_key(provider, new_name)?;
    rename_secret_unchecked(provider, old_name, new_name).map(|_| ())
}

pub(crate) struct SecretRename {
    provider: String,
    old_name: String,
    new_name: String,
    history: crate::codex_history::HistoryRewrite,
    _locks: Vec<std::fs::File>,
}

impl SecretRename {
    pub(crate) fn rollback(self) -> io::Result<()> {
        let home = profile_home(&self.provider, &self.new_name);
        let history = self.history.rollback(&home).err();
        let moved = move_secret_unchecked(&self.provider, &self.new_name, &self.old_name).err();
        if history.is_some() || moved.is_some() {
            return Err(io::Error::other(format!(
                "rename rollback failed: history={history:?}; profile={moved:?}"
            )));
        }
        Ok(())
    }
}

pub(crate) fn rename_secret_unchecked(
    provider: &str,
    old_name: &str,
    new_name: &str,
) -> io::Result<SecretRename> {
    let from = std::path::absolute(profile_home(provider, old_name))?;
    let to = std::path::absolute(profile_home(provider, new_name))?;
    let codex = crate::naming::normalize_provider_key(provider) == "codex";
    let locks = if codex {
        crate::codex_history::lock_idle_profile(&from)?
    } else {
        Vec::new()
    };
    move_secret_unchecked(provider, old_name, new_name)?;
    let mut renamed = SecretRename {
        provider: provider.into(),
        old_name: old_name.into(),
        new_name: new_name.into(),
        history: Default::default(),
        _locks: locks,
    };
    if codex && to.is_dir() {
        if let Err(error) = renamed.history.apply(&to, &from, &to) {
            let rollback = renamed.rollback().err();
            return Err(io::Error::other(format!("{error}; rollback={rollback:?}")));
        }
    }
    Ok(renamed)
}

fn move_secret_unchecked(provider: &str, old_name: &str, new_name: &str) -> io::Result<()> {
    if old_name.is_empty() || new_name.is_empty() || old_name == new_name {
        return Err(io::Error::other(
            "Invalid rename: old and new names must differ and be non-empty",
        ));
    }
    let from = profile_home(provider, old_name);
    let to = profile_home(provider, new_name);
    if path_exists(&to)? {
        return Err(already_exists(provider, new_name));
    }

    let own_item = claude_own_service(provider, new_name);
    let raw = if let Some(leftover) = &own_item {
        // No account has the new name, so an item there was left by a removed one.
        keychain_delete(leftover)?;
        sync_claude_items(provider, old_name);
        keychain_read_result(&claude_profile_service(provider, old_name))?
    } else if is_mac_claude(provider) {
        if keychain_read_result(&claude_profile_service(provider, new_name))?.is_some() {
            return Err(already_exists(provider, new_name));
        }
        keychain_read_result(&claude_profile_service(provider, old_name))?
    } else {
        None
    };

    if !path_exists(&from)? && raw.is_none() {
        return Ok(());
    }

    if let Some(raw) = &raw {
        keychain_write(&claude_profile_service(provider, new_name), raw)?;
        if let Err(error) = keychain_delete(&claude_profile_service(provider, old_name)) {
            let _ = keychain_delete(&claude_profile_service(provider, new_name));
            return Err(error);
        }
        delete_legacy(provider, old_name);
    }

    if path_exists(&from)? {
        std::fs::create_dir_all(crate::platform::profiles_dir())?;
        if let Err(error) = std::fs::rename(&from, &to) {
            if let Some(raw) = &raw {
                rollback_keychain(provider, old_name, new_name, raw);
            }
            return Err(error);
        }
    }
    Ok(())
}

pub fn get_secret_result(provider: &str, name: &str) -> io::Result<Option<String>> {
    if !is_mac_claude(provider) && legacy_profile_service(provider, name).is_some() {
        // aas keeps this profile in the file store, but Claude Code's own item still has to
        // follow the profile to its new path.
        sync_claude_items(provider, name);
    }
    if is_mac_claude(provider) {
        let current = keychain_read_result(&claude_profile_service(provider, name))?;
        if let Some(v) = reconcile_legacy(provider, name, current) {
            return Ok(Some(v));
        }
    }
    match std::fs::read_to_string(profile_credential_path(provider, name)) {
        Ok(s) if !s.is_empty() => Ok(Some(s)),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub fn get_secret(provider: &str, name: &str) -> Option<String> {
    get_secret_result(provider, name).ok().flatten()
}

/// Reversible removal handle. The live profile is atomically moved out of its public location;
/// recursive cleanup happens only after metadata commits. A cleanup failure therefore leaves a
/// private tombstone instead of a half-deleted live profile.
pub struct SecretQuarantine {
    provider: String,
    name: String,
    original_home: PathBuf,
    tombstone: Option<PathBuf>,
    keychain_value: Option<String>,
}

impl SecretQuarantine {
    pub fn rollback(mut self) -> io::Result<()> {
        let mut errors = Vec::new();
        if let Some(tombstone) = self.tombstone.take() {
            if let Err(error) = std::fs::rename(&tombstone, &self.original_home) {
                errors.push(format!("profile={error}"));
            }
        }
        if let Some(raw) = self.keychain_value.take() {
            if let Err(error) =
                keychain_write(&claude_profile_service(&self.provider, &self.name), &raw)
            {
                errors.push(format!("keychain={error}"));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(io::Error::other(errors.join(", ")))
        }
    }

    /// Permanently clean the quarantined tree. If an open NFS file prevents cleanup, the error
    /// includes the tombstone path; the logical credential remains removed and can be collected
    /// after the process holding the file exits.
    pub fn commit(mut self) -> io::Result<()> {
        let Some(tombstone) = self.tombstone.take() else {
            return Ok(());
        };
        remove_dir_if_exists(&tombstone).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "deferred profile cleanup at {}: {error}",
                    tombstone.display()
                ),
            )
        })
    }
}

pub fn quarantine_secret(provider: &str, name: &str) -> io::Result<SecretQuarantine> {
    let original_home = profile_home(provider, name);
    let keychain_value = if is_mac_claude(provider) {
        keychain_read_result(&claude_profile_service(provider, name))?
    } else {
        None
    };
    let tombstone = if path_exists(&original_home)? {
        let parent = crate::platform::profiles_dir();
        std::fs::create_dir_all(&parent)?;
        set_0700(&parent)?;
        let seq = SECRET_REMOVE_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!(
            ".deleted-{}.{}.{}",
            crate::naming::safe_profile_dir_name(provider, name),
            std::process::id(),
            seq
        ));
        std::fs::rename(&original_home, &path)?;
        Some(path)
    } else {
        None
    };

    if is_mac_claude(provider) {
        if let Err(error) = keychain_delete(&claude_profile_service(provider, name)) {
            let mut rollback_errors = Vec::new();
            if let Some(path) = &tombstone {
                if let Err(rollback) = std::fs::rename(path, &original_home) {
                    rollback_errors.push(format!("profile={rollback}"));
                }
            }
            if let Some(raw) = &keychain_value {
                if let Err(rollback) = keychain_write(&claude_profile_service(provider, name), raw)
                {
                    rollback_errors.push(format!("keychain={rollback}"));
                }
            }
            return Err(io::Error::other(format!(
                "{error}; rollback: {}",
                if rollback_errors.is_empty() {
                    "completed".to_string()
                } else {
                    rollback_errors.join(", ")
                }
            )));
        }
    }

    delete_legacy(provider, name);
    Ok(SecretQuarantine {
        provider: provider.to_string(),
        name: name.to_string(),
        original_home,
        tombstone,
        keychain_value,
    })
}

/// Retry cleanup of tombstones left by an earlier logical removal. Callers must hold the same
/// provider lifecycle lock used by `quarantine_secret`, so an in-flight rollback cannot race this
/// garbage collection.
pub fn cleanup_quarantines(provider: &str, name: &str) -> io::Result<usize> {
    let parent = crate::platform::profiles_dir();
    let prefix = format!(
        ".deleted-{}.",
        crate::naming::safe_profile_dir_name(provider, name)
    );
    let entries = match std::fs::read_dir(&parent) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let mut removed = 0;
    for entry in entries {
        let entry = entry?;
        let file_name = entry.file_name();
        if !file_name.to_string_lossy().starts_with(&prefix) {
            continue;
        }
        let file_type = entry.file_type()?;
        if !file_type.is_dir() || file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        remove_dir_if_exists(&path).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("deferred profile cleanup at {}: {error}", path.display()),
            )
        })?;
        removed += 1;
    }
    Ok(removed)
}

pub fn delete_secret(provider: &str, name: &str) -> io::Result<()> {
    // First, since the profile directory is the only record of the item's name. It is kept when the
    // item cannot be deleted, but without the login in it.
    if let Err(error) = delete_claude_own_item(provider, name) {
        remove_file_if_exists(&profile_credential_path(provider, name))?;
        return Err(error);
    }
    quarantine_secret(provider, name)?.commit()
}

#[cfg(unix)]
fn set_0700(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
}
#[cfg(not(unix))]
fn set_0700(_path: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn set_0600(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}
#[cfg(not(unix))]
fn set_0600(_path: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::ENV_LOCK;

    #[test]
    fn keychain_opt_out_forces_the_file_store() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        std::env::remove_var("AAS_NO_KEYCHAIN");
        assert_eq!(is_mac_claude("claude"), cfg!(target_os = "macos"));

        std::env::set_var("AAS_NO_KEYCHAIN", "1");
        assert!(
            !is_mac_claude("claude"),
            "opt-out must route Claude credentials to the file store"
        );

        // An explicit "0" (and an empty value) means the Keychain stays in use, so exporting the
        // variable as off cannot silently move credentials.
        std::env::set_var("AAS_NO_KEYCHAIN", "0");
        assert_eq!(is_mac_claude("claude"), cfg!(target_os = "macos"));
        std::env::set_var("AAS_NO_KEYCHAIN", "");
        assert_eq!(is_mac_claude("claude"), cfg!(target_os = "macos"));

        std::env::remove_var("AAS_NO_KEYCHAIN");
    }

    /// Someone can sign in to another account inside a session; renewing the stored login must not
    /// replace that one.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_renewal_reaches_claudes_own_item_only_while_it_holds_the_renewed_login() {
        use std::os::unix::fs::PermissionsExt;
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let dir = std::env::temp_dir().join(format!("aas-own-item-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // A stand-in for the one item there is; the real Keychain is not touched.
        let item = dir.join("item");
        let security = dir.join("security");
        std::fs::write(
            &security,
            format!(
                "#!/bin/sh\nif [ \"$1\" = -q ]; then read -r line; printf '%s' \"$line\" | \
                 sed 's/.* -X //' | xxd -r -p > '{0}'; else cat '{0}'; fi\n",
                item.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&security, std::fs::Permissions::from_mode(0o700)).unwrap();
        crate::test_program::settle(&security);
        let path = std::env::var("PATH").unwrap();
        std::env::set_var("PATH", format!("{}:{path}", dir.display()));
        std::env::set_var("AAS_CONFIG_DIR", dir.join("aas"));
        std::env::set_var("AAS_NO_KEYCHAIN", "1");

        let login = |token: &str| {
            serde_json::json!({"claudeAiOauth":{"accessToken":token,"refreshToken":token}})
                .to_string()
        };
        let after_renewal = |held: &str| {
            std::fs::write(&item, login(held)).unwrap();
            AccountStore::open_default()
                .add(crate::model::AccountRecord::new("claude", "work"))
                .unwrap();
            set_renewed_secret("claude", "work", &login("used"), &login("renewed")).unwrap();
            std::fs::read_to_string(&item).unwrap()
        };
        let (same, other) = (after_renewal("used"), after_renewal("other"));

        std::env::remove_var("AAS_NO_KEYCHAIN");
        std::env::remove_var("AAS_CONFIG_DIR");
        std::env::set_var("PATH", path);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(claude_sign_in(&same), claude_sign_in(&login("renewed")));
        assert_eq!(claude_sign_in(&other), claude_sign_in(&login("other")));
    }

    /// The Keychain tool can fail with nothing to delete, after it deleted the item, or in a way that
    /// leaves it unknown whether it did.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_failed_delete_leaves_a_copy_of_a_credential_too_long_for_the_keychain() {
        use std::os::unix::fs::PermissionsExt;
        const SECURITY: &str = r#"#!/bin/sh
dir=$(dirname "$0")
[ -e "$dir/locked" ] && exit 36
if [ "$1" = delete-generic-password ]; then
  case $(cat "$dir/then") in
    gone) rm "$dir/item" ;;
    locked) : > "$dir/locked" ;;
  esac
  exit 36
fi
[ -e "$dir/item" ] || exit 44
cat "$dir/item"
"#;
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let dir = std::env::temp_dir().join(format!("aas-failed-delete-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // A stand-in for the one item there is; the real Keychain is not touched.
        let security = dir.join("security");
        std::fs::write(&security, SECURITY).unwrap();
        std::fs::set_permissions(&security, std::fs::Permissions::from_mode(0o700)).unwrap();
        crate::test_program::settle(&security);
        let path = std::env::var("PATH").unwrap();
        std::env::set_var("PATH", format!("{}:{path}", dir.display()));
        std::env::set_var("AAS_CONFIG_DIR", dir.join("aas"));
        std::env::remove_var("AAS_NO_KEYCHAIN");
        AccountStore::open_default()
            .add(crate::model::AccountRecord::new("claude", "work"))
            .unwrap();

        let long = "a".repeat(crate::keychain::SECURITY_CLI_MAX_PASSWORD_BYTES + 1);
        let file = profile_credential_path("claude", "work");
        let after = |item: bool, then: &str, before: Option<&str>| {
            for left in [&dir.join("locked"), &dir.join("item"), &file] {
                remove_file_if_exists(left).unwrap();
            }
            std::fs::write(dir.join("then"), then).unwrap();
            if item {
                std::fs::write(dir.join("item"), "in the item").unwrap();
            }
            if let Some(before) = before {
                write_restricted_file(&file, before).unwrap();
            }
            let stored = set_secret("claude", "work", &long).is_ok();
            let now = std::fs::read_to_string(&file).ok();
            (
                stored,
                now.map(|now| if now == long { "new".into() } else { now }),
            )
        };
        let results = [
            after(false, "", Some("before")),
            after(true, "gone", Some("before")),
            after(true, "locked", Some("before")),
            after(true, "", Some("before")),
            after(true, "", None),
        ];

        std::env::remove_var("AAS_CONFIG_DIR");
        std::env::set_var("PATH", path);
        let _ = std::fs::remove_dir_all(&dir);
        let expected = [
            (true, Some("new".to_string())),
            (true, Some("new".into())),
            (false, Some("new".into())),
            (false, Some("before".into())),
            (false, None),
        ];
        assert_eq!(results, expected);
    }

    #[test]
    fn file_provider_roundtrip() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        // Use a codex-style (file-backed) provider under a temp AAS_CONFIG_DIR.
        let dir = std::env::temp_dir().join(format!(
            "aas-secure-{}-{:p}",
            std::process::id(),
            &() as *const _
        ));
        std::env::set_var("AAS_CONFIG_DIR", &dir);
        #[cfg(target_os = "macos")]
        let path = {
            // An empty Keychain; the real one is not touched.
            use std::os::unix::fs::PermissionsExt;
            let bin = dir.join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            let security = bin.join("security");
            std::fs::write(&security, "#!/bin/sh\nexit 44\n").unwrap();
            std::fs::set_permissions(&security, std::fs::Permissions::from_mode(0o700)).unwrap();
            crate::test_program::settle(&security);
            let path = std::env::var("PATH").unwrap();
            std::env::set_var("PATH", format!("{}:{path}", bin.display()));
            path
        };
        set_secret("codex", "t.codex", "hello-cred").unwrap();
        assert_eq!(
            get_secret("codex", "t.codex").as_deref(),
            Some("hello-cred")
        );
        delete_secret("codex", "t.codex").unwrap();
        assert_eq!(get_secret("codex", "t.codex"), None);

        #[cfg(target_os = "macos")]
        {
            let store = AccountStore::open_default();
            store
                .add(crate::model::AccountRecord::new("claude", "large.test"))
                .unwrap();
            let raw = "a".repeat(crate::keychain::SECURITY_CLI_MAX_PASSWORD_BYTES + 1);
            set_secret("claude", "large.test", &raw).unwrap();
            assert_eq!(
                std::fs::read_to_string(profile_credential_path("claude", "large.test")).unwrap(),
                raw
            );
            // The idempotent path used immediately after native Claude login must also succeed.
            set_secret("claude", "large.test", &raw).unwrap();
            assert_eq!(
                get_secret("claude", "large.test").as_deref(),
                Some(raw.as_str())
            );
            delete_secret("claude", "large.test").unwrap();
            std::env::set_var("PATH", path);
        }

        std::env::remove_var("AAS_CONFIG_DIR");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quarantined_profile_can_be_fully_rolled_back() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let dir = std::env::temp_dir().join(format!(
            "aas-quarantine-test-{}-{}",
            std::process::id(),
            SECRET_REMOVE_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::env::set_var("AAS_CONFIG_DIR", &dir);
        let store = AccountStore::open_default();
        store
            .add(crate::model::AccountRecord::new("codex", "victim"))
            .unwrap();
        set_secret("codex", "victim", "credential").unwrap();
        let home = profile_home("codex", "victim");
        std::fs::write(home.join("settings.json"), "keep-me").unwrap();

        let quarantine = quarantine_secret("codex", "victim").unwrap();
        assert!(!home.exists());
        quarantine.rollback().unwrap();
        assert_eq!(get_secret("codex", "victim").as_deref(), Some("credential"));
        assert_eq!(
            std::fs::read_to_string(home.join("settings.json")).unwrap(),
            "keep-me"
        );

        std::env::remove_var("AAS_CONFIG_DIR");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deferred_quarantine_cleanup_is_scoped_to_one_account() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let dir = std::env::temp_dir().join(format!(
            "aas-quarantine-cleanup-test-{}-{}",
            std::process::id(),
            SECRET_REMOVE_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::env::set_var("AAS_CONFIG_DIR", &dir);
        let profiles = crate::platform::profiles_dir();
        let target = profiles.join(".deleted-codex-victim.1.1");
        let unrelated = profiles.join(".deleted-codex-other.1.1");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::create_dir_all(&unrelated).unwrap();
        std::fs::write(target.join("stale"), "x").unwrap();

        assert_eq!(cleanup_quarantines("codex", "victim").unwrap(), 1);
        assert!(!target.exists());
        assert!(unrelated.exists());

        std::env::remove_var("AAS_CONFIG_DIR");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn restricted_writer_publishes_mode_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "aas-restricted-test-{}-{}",
            std::process::id(),
            SECRET_WRITE_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let path = dir.join("bundle.age");
        write_restricted_bytes(&path, b"secret").unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn private_new_output_never_overwrites_or_follows_symlinks() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = std::env::temp_dir().join(format!(
            "aas-private-output-test-{}-{}",
            std::process::id(),
            SECRET_WRITE_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let output = dir.join("bundle.json");
        write_private_new(&output, b"first").unwrap();
        assert!(write_private_new(&output, b"second").is_err());
        assert_eq!(std::fs::read(&output).unwrap(), b"first");
        assert_eq!(
            std::fs::metadata(&output).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o755
        );

        let target = dir.join("target");
        std::fs::write(&target, "untouched").unwrap();
        let link = dir.join("linked-export");
        symlink(&target, &link).unwrap();
        assert!(write_private_new(&link, b"secret").is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "untouched");
        let _ = std::fs::remove_dir_all(dir);
    }
}
