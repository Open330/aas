//! Export/import a portable credential **bundle** for moving all accounts to another host:
//! `export_bundle` collects every account + its credential; `import_bundle` recreates them
//! (writing each secret to the local keychain / profile home).

use aas_core::model::AccountRecord;
use aas_core::naming::normalize_provider_key;
use aas_core::secure_store;
use aas_core::store::{AccountStore, StoreError};
use age::secrecy::SecretString;
use serde::{Deserialize, Serialize};

// ---- portable credential bundle (host → host migration) ----

#[derive(Serialize, Deserialize)]
pub struct BundleAccount {
    #[serde(flatten)]
    pub record: AccountRecord,
    /// The raw stored credential (OAuth JSON / auth.json / API key). May be absent.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub credential: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct Bundle {
    pub version: u32,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub exported_at: Option<String>,
    pub accounts: Vec<BundleAccount>,
}

/// Prefix emitted by the age file format. Used only to decide whether a passphrase prompt is
/// needed; [`decrypt_bundle`] still performs the authenticated format validation.
pub const AGE_HEADER: &[u8] = b"age-encryption.org/v1\n";

pub fn is_encrypted_bundle(data: &[u8]) -> bool {
    data.starts_with(AGE_HEADER)
}

/// Encrypt a portable bundle with age's passphrase recipient (scrypt + authenticated
/// encryption). The result is compatible with the `age` / `rage` command-line tools.
pub fn encrypt_bundle(bundle: &Bundle, passphrase: &str) -> anyhow::Result<Vec<u8>> {
    if passphrase.is_empty() {
        anyhow::bail!("vault passphrase cannot be empty");
    }
    let plaintext = serde_json::to_vec_pretty(bundle)?;
    let recipient = age::scrypt::Recipient::new(SecretString::from(passphrase.to_owned()));
    age::encrypt(&recipient, &plaintext)
        .map_err(|error| anyhow::anyhow!("could not encrypt vault: {error}"))
}

/// Decrypt and parse a passphrase-encrypted age bundle.
pub fn decrypt_bundle(data: &[u8], passphrase: &str) -> anyhow::Result<Bundle> {
    if passphrase.is_empty() {
        anyhow::bail!("vault passphrase cannot be empty");
    }
    let identity = age::scrypt::Identity::new(SecretString::from(passphrase.to_owned()));
    let plaintext = age::decrypt(&identity, data)
        .map_err(|error| anyhow::anyhow!("could not decrypt vault: {error}"))?;
    parse_bundle(&plaintext)
}

/// Parse a plaintext bundle. serde quotes the value it could not use, which in a malformed bundle
/// can be a credential, so the error only says where it is.
pub fn parse_bundle(data: &[u8]) -> anyhow::Result<Bundle> {
    serde_json::from_slice(data).map_err(|error| {
        anyhow::anyhow!(
            "not a valid aas bundle ({:?} error at line {}, column {})",
            error.classify(),
            error.line(),
            error.column()
        )
    })
}

/// Collect every account + its credential into a portable bundle.
pub fn export_bundle() -> anyhow::Result<Bundle> {
    let store = AccountStore::open_default();
    let accounts = store
        .list(None)?
        .into_iter()
        .map(|a| -> anyhow::Result<BundleAccount> {
            let credential = secure_store::get_secret_result(&a.provider, &a.name)?;
            Ok(BundleAccount {
                record: a,
                credential,
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(Bundle {
        version: 1,
        exported_at: Some(aas_core::model::now_iso()),
        accounts,
    })
}

#[derive(Debug, Default)]
pub struct RestoreReport {
    pub accounts: usize,
    pub credentials: usize,
    /// Accounts skipped because the name is already used here, by another provider or login.
    pub conflicts: Vec<String>,
    /// Imported accounts whose bundle entry had no credential.
    pub without_credential: Vec<String>,
    /// Imported accounts whose credential could not be stored at all.
    pub failed: Vec<String>,
}

/// Why the account stored here under this name is certainly not the one in the bundle.
fn another_login(here: &AccountRecord, secret: &str, there: &BundleAccount) -> Option<String> {
    let differ = |a: &Option<String>, b: &Option<String>| match (a, b) {
        (Some(a), Some(b)) => !a.eq_ignore_ascii_case(b),
        _ => false,
    };
    let what = if differ(&here.email, &there.record.email) {
        let email = |record: &AccountRecord| record.email.clone().unwrap_or_default();
        format!("is {} here and {} there", email(here), email(&there.record))
    } else {
        // One person in two organizations or workspaces. Without a credential nothing is replaced.
        let there_credential = there.credential.as_deref()?;
        let organization = |record: &AccountRecord| record.organization().map(String::from);
        let workspace = |raw: &str| {
            let login: serde_json::Value = serde_json::from_str(raw).ok()?;
            Some(
                login
                    .get("tokens")?
                    .get("account_id")?
                    .as_str()?
                    .to_string(),
            )
        };
        let there_workspace = workspace(there_credential);
        if !differ(&organization(here), &organization(&there.record))
            && !differ(&workspace(secret), &there_workspace)
        {
            return None;
        }
        "is of another organization there".to_string()
    };
    Some(format!(
        "{what}. To have both, rename this one and import again: aas rename {} <new name>",
        aas_core::naming::shell_arg(&here.name)
    ))
}

fn restore_account(
    store: &AccountStore,
    provider: &str,
    name: &str,
    previous: Option<AccountRecord>,
) -> Result<(), StoreError> {
    match previous {
        Some(record) => store.add(record).map(|_| ()),
        None => store.remove(provider, name).map(|_| ()),
    }
}

/// Recreate accounts + credentials from a bundle on this host.
pub fn import_bundle(bundle: &Bundle) -> RestoreReport {
    let store = AccountStore::open_default();
    let mut report = RestoreReport::default();
    for ba in &bundle.accounts {
        let id = format!("{}/{}", ba.record.provider, ba.record.name);
        let provider_key = normalize_provider_key(&ba.record.provider);
        let _lifecycle = match aas_core::keyed_lock::acquire("credential-lifecycle", &provider_key)
        {
            Ok(lock) => lock,
            Err(error) => {
                report
                    .failed
                    .push(format!("{id}: could not acquire lifecycle lock: {error}"));
                continue;
            }
        };
        if let Err(error) = store.validate_account_identity(&ba.record.provider, &ba.record.name) {
            let detail = format!("{id}: {error}");
            if matches!(
                error,
                StoreError::NameConflict { .. } | StoreError::StorageConflict { .. }
            ) {
                report.conflicts.push(detail);
            } else {
                report.failed.push(detail);
            }
            continue;
        }
        let previous_account = match store.get(&ba.record.provider, &ba.record.name) {
            Ok(record) => record,
            Err(error) => {
                report.failed.push(format!("{id}: {error}"));
                continue;
            }
        };
        let previous_secret =
            match secure_store::get_secret_result(&ba.record.provider, &ba.record.name) {
                Ok(secret) => secret,
                Err(error) => {
                    report.failed.push(format!(
                        "{id}: could not read existing credential before import: {error}"
                    ));
                    continue;
                }
            };

        if let (Some(here), Some(secret)) = (&previous_account, &previous_secret) {
            if let Some(why) = another_login(here, secret, ba) {
                report.conflicts.push(format!("{id}: {why}"));
                continue;
            }
        }

        let mut stored = None;
        if let Some(credential) = &ba.credential {
            match secure_store::set_secret_with_safe_fallback(
                &ba.record.provider,
                &ba.record.name,
                credential,
            ) {
                Ok(secret) => stored = Some(secret),
                Err(error) => {
                    let rollback = secure_store::restore_secret(
                        &ba.record.provider,
                        &ba.record.name,
                        previous_secret.as_deref(),
                    )
                    .err();
                    report.failed.push(format!(
                        "{id}: could not store credential: {error}; rollback={rollback:?}"
                    ));
                    continue;
                }
            }
        }

        let mut record = ba.record.clone();
        if aas_core::naming::normalize_provider_key(&record.provider) == "claude" {
            if ba.credential.is_none() || ba.credential == previous_secret {
                // The login stays, and so does what is known of it.
                record.omit_organization();
            } else {
                let organization = record.organization().map(String::from);
                let here = aas_core::model::profile_organization(&record.name).map(|(_, id)| id);
                if organization.is_some() || here.is_some() || previous_secret.is_some() {
                    record.set_organization(organization.as_deref(), here.as_deref());
                }
            }
        }
        match store.add(record) {
            Ok(_) => {
                report.accounts += 1;
                if let Some(secret) = stored {
                    secret.commit();
                    report.credentials += 1;
                    aas_core::usage_cache::invalidate(&id);
                } else {
                    report.without_credential.push(id);
                }
            }
            Err(error) => {
                let account_rollback = restore_account(
                    &store,
                    &ba.record.provider,
                    &ba.record.name,
                    previous_account,
                )
                .err();
                let secret_rollback = if stored.is_some() {
                    secure_store::restore_secret(
                        &ba.record.provider,
                        &ba.record.name,
                        previous_secret.as_deref(),
                    )
                    .err()
                } else {
                    None
                };
                let detail = format!(
                    "{id}: {error}; account rollback={account_rollback:?}; credential rollback={secret_rollback:?}"
                );
                if matches!(
                    error,
                    StoreError::NameConflict { .. } | StoreError::StorageConflict { .. }
                ) {
                    report.conflicts.push(detail);
                } else {
                    report.failed.push(detail);
                }
            }
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn a_malformed_bundle_error_does_not_quote_its_contents() {
        // `Bundle` has no `Debug` on purpose: it would make credentials printable.
        let error = parse_bundle(br#"{"version":1,"accounts":"sk-secret-value"}"#)
            .err()
            .unwrap();
        let text = format!("{error:#}");
        assert!(!text.contains("sk-secret-value"), "{text}");
        assert!(text.contains("line 1"), "{text}");
    }

    #[test]
    fn bundle_round_trip_preserves_account_metadata_and_credential() {
        let mut record = AccountRecord::new("codex", "work");
        record.share = Some(Vec::new());
        record.profile_type = Some(aas_core::model::ProfileType::Isolated);
        let bundle = Bundle {
            version: 1,
            exported_at: Some("2026-07-10T00:00:00.000Z".into()),
            accounts: vec![BundleAccount {
                record,
                credential: Some("secret".into()),
            }],
        };

        let json = serde_json::to_string(&bundle).unwrap();
        let decoded: Bundle = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.version, 1);
        assert_eq!(decoded.accounts[0].record.share, Some(Vec::new()));
        assert_eq!(
            decoded.accounts[0].record.profile_type,
            Some(aas_core::model::ProfileType::Isolated)
        );
        assert_eq!(decoded.accounts[0].credential.as_deref(), Some("secret"));
    }

    #[test]
    fn a_login_of_someone_else_under_the_same_name_is_told_apart() {
        let record = |email: Option<&str>| {
            let mut record = AccountRecord::new("codex", "work");
            record.email = email.map(String::from);
            record
        };
        let login = |id: &str| format!(r#"{{"tokens":{{"account_id":"{id}"}}}}"#);
        let there = |email: Option<&str>, id: &str| BundleAccount {
            record: record(email),
            credential: Some(login(id)),
        };
        let mine = record(Some("me@home.example"));
        let told = |other: &BundleAccount| another_login(&mine, &login("one"), other);
        assert_eq!(told(&there(Some("Me@home.example"), "one")), None);
        assert_eq!(told(&there(None, "one")), None);
        assert!(told(&there(Some("you@home.example"), "one")).is_some());
        assert!(told(&there(Some("me@home.example"), "two")).is_some());
    }

    #[test]
    fn missing_optional_bundle_fields_are_backward_compatible() {
        let json = r#"{"version":1,"accounts":[{"provider":"zai","name":"work","addedAt":"2026-07-10T00:00:00.000Z"}]}"#;
        let decoded: Bundle = serde_json::from_str(json).unwrap();
        assert!(decoded.exported_at.is_none());
        assert!(decoded.accounts[0].credential.is_none());
    }

    #[test]
    fn encrypted_bundle_round_trip() {
        let bundle = Bundle {
            version: 1,
            exported_at: Some("2026-07-11T00:00:00.000Z".into()),
            accounts: vec![BundleAccount {
                record: AccountRecord::new("codex", "work"),
                credential: Some("very-secret".into()),
            }],
        };

        let encrypted = encrypt_bundle(&bundle, "correct horse battery staple").unwrap();
        assert!(is_encrypted_bundle(&encrypted));
        assert!(!String::from_utf8_lossy(&encrypted).contains("very-secret"));

        let decoded = decrypt_bundle(&encrypted, "correct horse battery staple").unwrap();
        assert_eq!(decoded.accounts[0].record.name, "work");
        assert_eq!(
            decoded.accounts[0].credential.as_deref(),
            Some("very-secret")
        );
        assert!(decrypt_bundle(&encrypted, "wrong passphrase").is_err());
    }

    #[test]
    fn credential_storage_failure_does_not_leave_account_metadata() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "aas-import-rollback-{}-{}",
            std::process::id(),
            nonce
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("profiles"), "blocks profile creation").unwrap();
        std::env::set_var("AAS_CONFIG_DIR", &dir);
        let bundle = Bundle {
            version: 1,
            exported_at: None,
            accounts: vec![BundleAccount {
                record: AccountRecord::new("codex", "victim"),
                credential: Some("secret".into()),
            }],
        };

        let report = import_bundle(&bundle);
        assert_eq!(report.accounts, 0);
        assert_eq!(report.credentials, 0);
        assert_eq!(report.failed.len(), 1);
        assert!(AccountStore::open_default().list(None).unwrap().is_empty());

        std::env::remove_var("AAS_CONFIG_DIR");
        let _ = std::fs::remove_dir_all(dir);
    }
}
