//! Provider adapters (claude/codex/grok/zai/cursor/pi/agy): credential storage, auth/switch/refresh,
//! and structured [`Usage`]. Ported from asx `src/providers/*`. See `docs/PARITY_SPEC.md` §F.
//!
//! Unlike asx (which returns a preformatted color string), `usage()` returns structured
//! [`Usage`]/[`aas_core::usage::Meter`] data so the CLI can render bars/tables/colors and fan out `list -u`.

use aas_core::naming::normalize_provider;
use aas_core::usage::Usage;
use std::fs::File;

mod agy;
mod claude;
mod codex;
mod common;
mod cursor;
mod key_adapter;
mod pi;
mod snapshot;

pub use agy::FILE_TOKEN_STORAGE_ENV as AGY_FILE_TOKEN_STORAGE_ENV;
pub use agy::LOGIN_FILE_STORAGE_ENV as AGY_LOGIN_FILE_STORAGE_ENV;
pub use key_adapter::{trusted_endpoint_base, KeyEndpoint};
pub use snapshot::{
    resolve_scope, snapshot, snapshot_sorted, snapshot_sorted_with_cache, AccountUsage,
    UsageCacheMode, STALE_MAX_AGE_MS,
};

/// The adapters the CLI drives. `Grok`/`Zai` share `key_adapter`; `Cursor` is a marker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    Claude,
    Codex,
    Grok,
    Zai,
    Kimi,
    Cursor,
    Pi,
    Agy,
}

/// Result of a credential refresh. `needs_relogin` = the refresh token is revoked/absent, so
/// the caller should fall back to the native login flow.
#[derive(Debug, Clone)]
pub struct RefreshOutcome {
    pub ok: bool,
    pub message: String,
    pub needs_relogin: bool,
}

/// Resolve a provider name (with asx aliases: `claude-code`→claude, `xai`→grok) to a
/// [`Provider`]. `openai` and unknown names return `None`.
pub fn get_adapter(name: &str) -> Option<Provider> {
    match normalize_provider(name)?.as_str() {
        "claude" => Some(Provider::Claude),
        "codex" => Some(Provider::Codex),
        "grok" => Some(Provider::Grok),
        "zai" => Some(Provider::Zai),
        "kimi" => Some(Provider::Kimi),
        "cursor" => Some(Provider::Cursor),
        "pi" => Some(Provider::Pi),
        "agy" => Some(Provider::Agy),
        _ => None,
    }
}

/// asx `listKnownProviders()` order, with third-party key providers grouped after the natives.
pub fn all_providers() -> [Provider; 8] {
    [
        Provider::Claude,
        Provider::Codex,
        Provider::Zai,
        Provider::Grok,
        Provider::Kimi,
        Provider::Cursor,
        Provider::Pi,
        Provider::Agy,
    ]
}

impl Provider {
    async fn lifecycle_lock(&self) -> Result<File, String> {
        common::acquire_lock("credential-lifecycle", self.id())
            .await
            .map_err(|error| format!("could not acquire credential lifecycle lock: {error}"))
    }

    /// Canonical provider id.
    pub fn id(&self) -> &'static str {
        match self {
            Provider::Claude => "claude",
            Provider::Codex => "codex",
            Provider::Grok => "grok",
            Provider::Zai => "zai",
            Provider::Kimi => "kimi",
            Provider::Cursor => "cursor",
            Provider::Pi => "pi",
            Provider::Agy => "agy",
        }
    }

    /// Whether a live usage read takes seconds rather than one HTTP round trip. agy's usage comes
    /// from starting the CLI itself, which signs in and loads its configuration first.
    pub fn slow_usage(&self) -> bool {
        matches!(self, Provider::Agy)
    }

    /// Structured usage for the stored account (live fetch; failures land in `Usage::error`).
    pub async fn usage(&self, account: &str) -> Usage {
        match self {
            Provider::Claude => claude::usage(account).await,
            Provider::Codex => codex::usage(account).await,
            Provider::Grok => key_adapter::usage("grok", account).await,
            Provider::Zai => key_adapter::usage("zai", account).await,
            Provider::Kimi => key_adapter::usage("kimi", account).await,
            Provider::Cursor => cursor::usage(account),
            Provider::Pi => pi::usage(account).await,
            Provider::Agy => agy::usage(account).await,
        }
    }

    /// The credential currently live in the *system* (keychain / auth.json / env), if any.
    pub async fn current_credential(&self) -> Option<String> {
        match self {
            Provider::Claude => claude::current_credential().await,
            Provider::Codex => codex::current_credential().await,
            Provider::Grok => key_adapter::current_credential("grok").await,
            Provider::Zai => key_adapter::current_credential("zai").await,
            Provider::Kimi => key_adapter::current_credential("kimi").await,
            Provider::Cursor => cursor::current_credential().await,
            Provider::Pi => pi::current_credential().await,
            Provider::Agy => agy::current_credential().await,
        }
    }

    /// The credential `load_current` would store. For Grok that can be a key in the environment,
    /// which `current_credential` leaves out.
    pub async fn loadable_credential(&self) -> Option<String> {
        match self {
            Provider::Grok => key_adapter::loadable_credential("grok").await,
            _ => self.current_credential().await,
        }
    }

    /// The credential the provider's *native* store holds, ignoring an ambient environment
    /// override.
    ///
    /// `current_credential` answers "what would authenticate right now", which an exported
    /// `CLAUDE_CODE_OAUTH_TOKEN` can decide on its own. Asking instead whether an account has
    /// been materialized into the native store needs the store alone.
    pub async fn native_credential(&self) -> Option<String> {
        match self {
            Provider::Claude => claude::native_credential(),
            _ => self.current_credential().await,
        }
    }

    /// Whether a stored credential and the native store's hold the same login. agy renews its
    /// token in place, so only its refresh token identifies the login; every other provider's
    /// credential is compared as written.
    pub fn same_credential(&self, stored: &str, live: &str) -> bool {
        match self {
            Provider::Agy => agy::same_login(stored, live),
            _ => stored == live,
        }
    }

    /// Variables that supply this provider's credential from the environment, ahead of whatever its
    /// native store holds.
    pub fn credential_env(&self) -> Vec<String> {
        match self {
            Provider::Claude => vec!["CLAUDE_CODE_OAUTH_TOKEN".to_string()],
            Provider::Grok | Provider::Zai | Provider::Kimi => {
                key_adapter::env_key_names(self.id())
            }
            Provider::Codex | Provider::Cursor | Provider::Pi | Provider::Agy => Vec::new(),
        }
    }

    /// Email of the currently active login (used for auto-naming / metadata).
    pub async fn current_email(&self) -> Option<String> {
        match self {
            Provider::Claude => claude::current_email().await,
            Provider::Codex => codex::current_email().await,
            Provider::Grok => key_adapter::current_email("grok").await,
            Provider::Zai => key_adapter::current_email("zai").await,
            Provider::Kimi => key_adapter::current_email("kimi").await,
            Provider::Cursor => cursor::current_email().await,
            Provider::Pi => pi::current_email().await,
            Provider::Agy => agy::current_email().await,
        }
    }

    /// Snapshot the live system credential into the vault under `account`.
    pub async fn load_current(&self, account: &str, label: Option<&str>) -> anyhow::Result<()> {
        let _lock = self.lifecycle_lock().await.map_err(anyhow::Error::msg)?;
        match self {
            Provider::Claude => claude::load_current(account, label).await,
            Provider::Codex => codex::load_current(account, label).await,
            Provider::Grok => key_adapter::load_current("grok", account, label).await,
            Provider::Zai => key_adapter::load_current("zai", account, label).await,
            Provider::Kimi => key_adapter::load_current("kimi", account, label).await,
            Provider::Cursor => cursor::load_current(account, label).await,
            Provider::Pi => pi::load_current(account, label).await,
            Provider::Agy => agy::load_current(account, label).await,
        }
    }

    /// Make `account` the active credential for this provider (writes native store + marker).
    pub async fn switch_to(&self, account: &str) -> anyhow::Result<()> {
        let _lock = self.lifecycle_lock().await.map_err(anyhow::Error::msg)?;
        match self {
            Provider::Claude => claude::switch_to(account).await,
            Provider::Codex => codex::switch_to(account).await,
            Provider::Grok => key_adapter::switch_to("grok", account).await,
            Provider::Zai => key_adapter::switch_to("zai", account).await,
            Provider::Kimi => key_adapter::switch_to("kimi", account).await,
            Provider::Cursor => cursor::switch_to(account).await,
            Provider::Pi => pi::switch_to(account).await,
            Provider::Agy => agy::switch_to(account).await,
        }
    }

    /// Clear the *local* provider session (keychain entry / auth file) without revoking tokens.
    pub async fn clear_current(&self) -> anyhow::Result<()> {
        let _lock = self.lifecycle_lock().await.map_err(anyhow::Error::msg)?;
        match self {
            Provider::Claude => claude::clear_current().await,
            Provider::Codex => codex::clear_current().await,
            Provider::Grok => key_adapter::clear_current("grok").await,
            Provider::Zai => key_adapter::clear_current("zai").await,
            Provider::Kimi => key_adapter::clear_current("kimi").await,
            Provider::Cursor => cursor::clear_current().await,
            Provider::Pi => pi::clear_current().await,
            Provider::Agy => agy::clear_current().await,
        }
    }

    /// True if the stored credential is expired (within the +60s refresh skew).
    pub async fn is_expired(&self, account: &str) -> bool {
        match self {
            Provider::Claude => claude::is_expired(account).await,
            Provider::Codex => codex::is_expired(account).await,
            // Key/marker providers have no expiry.
            Provider::Grok => key_adapter::is_grok_expired(account),
            // agy renews its own access token at start-up and writes it back into the profile.
            Provider::Zai | Provider::Kimi | Provider::Cursor | Provider::Pi | Provider::Agy => {
                false
            }
        }
    }

    /// Refresh (rotate) the stored credential under a per-account cross-process lock.
    pub async fn refresh(&self, account: &str) -> RefreshOutcome {
        let _lock = match self.lifecycle_lock().await {
            Ok(lock) => lock,
            Err(message) => {
                return RefreshOutcome {
                    ok: false,
                    message,
                    needs_relogin: false,
                }
            }
        };
        self.refresh_unlocked(account).await
    }

    /// Refresh only when expired, checking again after acquiring the lock so simultaneous AAS
    /// callers coalesce into one token rotation.
    pub async fn refresh_if_expired(&self, account: &str) -> Option<RefreshOutcome> {
        if !self.is_expired(account).await {
            return None;
        }
        let lock = match self.lifecycle_lock().await {
            Ok(lock) => lock,
            Err(message) => {
                return Some(RefreshOutcome {
                    ok: false,
                    message,
                    needs_relogin: false,
                })
            }
        };
        if !self.is_expired(account).await {
            return None;
        }
        // Once rotation starts, keep the lock until the result is stored even if an
        // auto-picker cancels its snapshot while the agent session is still running.
        let provider = *self;
        let account = account.to_owned();
        let outcome = tokio::spawn(async move {
            let _lock = lock;
            provider.refresh_unlocked(&account).await
        })
        .await
        .unwrap_or_else(|error| RefreshOutcome {
            ok: false,
            message: format!("credential refresh task failed: {error}"),
            needs_relogin: false,
        });
        Some(outcome)
    }

    async fn refresh_unlocked(&self, account: &str) -> RefreshOutcome {
        match self {
            Provider::Claude => claude::refresh(account).await,
            Provider::Codex => codex::refresh(account).await,
            Provider::Grok => key_adapter::refresh_grok(account).await,
            Provider::Zai => key_adapter::refresh_outcome("zai"),
            Provider::Kimi => key_adapter::refresh_outcome("kimi"),
            Provider::Cursor => cursor::refresh_outcome(),
            Provider::Pi => RefreshOutcome {
                ok: true,
                message: "pi auth.json does not require a unified refresh".into(),
                needs_relogin: false,
            },
            Provider::Agy => RefreshOutcome {
                ok: true,
                message: "agy renews its own access token when it starts".into(),
                needs_relogin: false,
            },
        }
    }

    /// The native login command (argv), or `None` if the provider has no CLI login.
    pub fn login_command(&self) -> Option<Vec<String>> {
        match self {
            Provider::Claude => claude::login_command(),
            Provider::Codex => codex::login_command(),
            Provider::Grok => key_adapter::login_command("grok"),
            Provider::Zai => key_adapter::login_command("zai"),
            Provider::Kimi => key_adapter::login_command("kimi"),
            Provider::Cursor => cursor::login_command(),
            Provider::Pi => None,
            // agy has no login subcommand: a bare start signs in first (see `aas login`).
            Provider::Agy => Some(vec!["agy".to_string()]),
        }
    }

    /// Store a manually issued long-lived token (Claude only; error otherwise).
    pub async fn load_long_lived_token(&self, account: &str, token: &str) -> anyhow::Result<()> {
        match self {
            Provider::Claude => {
                let _lock = self.lifecycle_lock().await.map_err(anyhow::Error::msg)?;
                claude::load_long_lived_token(account, token).await
            }
            other => anyhow::bail!("{} does not support long-lived tokens", other.id()),
        }
    }

    /// Validate an API key against the provider and store it. `endpoint` names one of the
    /// provider's hosts (`aas login kimi --endpoint kimi-code`); `None` uses its default.
    pub async fn validate_and_store_key(
        &self,
        account: &str,
        key: &str,
        endpoint: Option<&str>,
    ) -> anyhow::Result<()> {
        if !self.takes_api_key_login() {
            anyhow::bail!("{} does not support API-key login", self.id());
        }
        let _lock = self.lifecycle_lock().await.map_err(anyhow::Error::msg)?;
        key_adapter::validate_and_store_key(self.id(), account, key, endpoint).await
    }

    /// Whether `aas login <provider>` prompts for a pasted API key instead of shelling out to a
    /// native login command.
    pub fn takes_api_key_login(&self) -> bool {
        key_adapter::takes_api_key_login(self.id())
    }

    /// The hosts this provider's login can target, when it has more than one. Kimi's platforms
    /// issue keys that are not interchangeable, so the choice is part of login.
    pub fn endpoints(&self) -> &'static [KeyEndpoint] {
        let all = key_adapter::endpoints(self.id());
        if all.len() > 1 {
            all
        } else {
            &[]
        }
    }

    /// Store an agy token document supplied through the headless `AAS_AGY_TOKEN_JSON` flow.
    pub async fn load_agy_token_json(&self, account: &str, raw: &str) -> anyhow::Result<()> {
        match self {
            Provider::Agy => {
                let _lock = self.lifecycle_lock().await.map_err(anyhow::Error::msg)?;
                agy::load_raw_and_activate(account, raw)
            }
            other => anyhow::bail!("{} does not accept AAS_AGY_TOKEN_JSON", other.id()),
        }
    }

    /// Store a complete Pi auth.json supplied through the headless `PI_AUTH_JSON` flow.
    pub async fn load_pi_auth_json(&self, account: &str, raw: &str) -> anyhow::Result<()> {
        match self {
            Provider::Pi => {
                let _lock = self.lifecycle_lock().await.map_err(anyhow::Error::msg)?;
                pi::load_raw_and_activate(account, raw)
            }
            other => anyhow::bail!("{} does not accept PI_AUTH_JSON", other.id()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adapter_resolution_and_aliases() {
        assert_eq!(get_adapter("claude"), Some(Provider::Claude));
        assert_eq!(get_adapter("claude-code"), Some(Provider::Claude));
        assert_eq!(get_adapter("Codex"), Some(Provider::Codex));
        assert_eq!(get_adapter("xai"), Some(Provider::Grok)); // alias
        assert_eq!(get_adapter("zai"), Some(Provider::Zai));
        assert_eq!(get_adapter("cursor"), Some(Provider::Cursor));
        assert_eq!(get_adapter("pi"), Some(Provider::Pi));
        assert_eq!(get_adapter("agy"), Some(Provider::Agy));
        assert_eq!(get_adapter("antigravity"), Some(Provider::Agy)); // alias
        assert_eq!(get_adapter("openai"), None); // known target, but no local adapter
        assert_eq!(get_adapter("nope"), None);
    }

    #[test]
    fn ids_and_order() {
        assert_eq!(Provider::Claude.id(), "claude");
        assert_eq!(Provider::Grok.id(), "grok");
        assert_eq!(Provider::Zai.id(), "zai");
        assert_eq!(Provider::Pi.id(), "pi");
        let order: Vec<&str> = all_providers().iter().map(|p| p.id()).collect();
        assert_eq!(
            order,
            ["claude", "codex", "zai", "grok", "kimi", "cursor", "pi", "agy"]
        );
    }

    #[tokio::test]
    async fn long_lived_and_key_login_are_provider_gated() {
        assert!(Provider::Codex
            .load_long_lived_token("x", "t")
            .await
            .is_err());
        assert!(Provider::Claude
            .validate_and_store_key("x", "k", None)
            .await
            .is_err());
    }

    #[test]
    fn api_key_login_and_endpoint_choice_come_from_the_provider_table() {
        assert!(Provider::Zai.takes_api_key_login());
        assert!(Provider::Kimi.takes_api_key_login());
        // Grok logs in through its own CLI, so a pasted key is not its login path.
        assert!(!Provider::Grok.takes_api_key_login());
        assert!(!Provider::Claude.takes_api_key_login());

        // Only providers with several incompatible platforms surface an endpoint choice.
        assert!(Provider::Zai.endpoints().is_empty());
        assert!(Provider::Grok.endpoints().is_empty());
        let kimi: Vec<&str> = Provider::Kimi.endpoints().iter().map(|e| e.id).collect();
        assert_eq!(kimi, ["moonshot-ai", "kimi-code", "moonshot-cn"]);
    }

    #[test]
    fn credential_env_lists_every_name_a_key_is_read_from() {
        assert_eq!(
            Provider::Claude.credential_env(),
            ["CLAUDE_CODE_OAUTH_TOKEN"]
        );
        assert_eq!(
            Provider::Grok.credential_env(),
            ["GROK_API_KEY", "GROK_KEY", "XAI_API_KEY"]
        );
        assert_eq!(
            Provider::Kimi.credential_env(),
            [
                "KIMI_API_KEY",
                "KIMI_KEY",
                "MOONSHOT_API_KEY",
                "MOONSHOT_KEY"
            ]
        );
        assert!(Provider::Codex.credential_env().is_empty());
    }

    #[test]
    fn kimi_resolves_through_its_moonshot_alias() {
        assert_eq!(get_adapter("kimi"), Some(Provider::Kimi));
        assert_eq!(get_adapter("moonshot"), Some(Provider::Kimi));
        assert_eq!(Provider::Kimi.id(), "kimi");
    }
}
