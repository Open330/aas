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
mod hold_signals;
mod key_adapter;
mod native_owner;
mod pi;
mod snapshot;
#[cfg(all(test, unix))]
#[path = "../../../tests/test_program.rs"]
mod test_program;

pub use agy::FILE_TOKEN_STORAGE_ENV as AGY_FILE_TOKEN_STORAGE_ENV;
pub use agy::LOGIN_FILE_STORAGE_ENV as AGY_LOGIN_FILE_STORAGE_ENV;
pub use claude::{
    delete_claude_item_command, older_claude_item_warning, take_renewals_claude_misses,
};
pub use hold_signals::{finish_renewals, stop_if_asked};
pub use key_adapter::{trusted_endpoint_base, KeyEndpoint};
pub use native_owner::Relation;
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

/// Where `end` first occurs outside a quoted argument, such as an account name with a space.
fn find_unquoted(command: &str, end: &str) -> Option<usize> {
    let (mut quote, mut escaped) = (None, false);
    command.char_indices().find_map(|(at, c)| {
        if std::mem::take(&mut escaped) {
            return None;
        }
        match quote {
            Some(open) if c == open => quote = None,
            None if command[at..].starts_with(end) => return Some(at),
            None if c == '\'' || c == '"' => quote = Some(c),
            // A shell keeps a backslash between single quotes as it is.
            None | Some('"') => escaped = c == '\\',
            Some(_) => {}
        }
        None
    })
}

/// The aas commands a message tells the user to run: after a colon up to the end of the sentence, or
/// in backquotes.
pub fn advised_commands(message: &str) -> Vec<&str> {
    let mut found = Vec::new();
    let mut rest = message;
    while let Some(at) = rest.find("aas ") {
        let (before, command) = rest.split_at(at);
        let end = if before.ends_with('`') {
            find_unquoted(command, "`")
        } else if before.ends_with(": ") {
            find_unquoted(command, ". ").or(Some(command.len()))
        } else {
            None
        };
        if let Some(end) = end {
            found.push(&command[..end]);
        }
        rest = &command[end.unwrap_or(4)..];
    }
    found
}

/// Whether a failure already gives the command that gets the user past it.
pub fn advises(message: &str) -> bool {
    advised_commands(message)
        .iter()
        .any(|command| command.starts_with("aas login ") || command.starts_with("aas load "))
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

/// Why a Claude login that matches no stored account may still be one's: a lookup that failed.
fn unchecked_owner(
    native: Option<&native_owner::Owner>,
    stored: &[native_owner::Candidate],
) -> Option<String> {
    if native.is_none() {
        return Some("its owner could not be looked up".into());
    }
    let names: Vec<_> = stored
        .iter()
        .filter(|account| account.owner.is_none() && !claude::is_long_lived(&account.secret))
        .map(|account| account.name.as_str())
        .collect();
    (!names.is_empty()).then(|| {
        format!(
            "it may belong to {}, whose stored login has expired or could not be looked up",
            names.join(" or ")
        )
    })
}

/// The logins there were before a new sign-in to an account.
pub struct LoginsBefore {
    /// What the native store held, if all of it was the account's or it held no login at all.
    own_native: Option<Vec<(String, Option<std::path::PathBuf>)>>,
    stored: Option<String>,
}

impl LoginsBefore {
    pub fn native_was_its_own(&self) -> bool {
        self.own_native.is_some()
    }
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

    /// Whether there may be a login that cannot be read, as in a locked Keychain. `native_credential`
    /// then says that there is none.
    pub fn native_login_is_unreadable(&self) -> bool {
        matches!(self, Provider::Claude)
            && claude::native_credentials().is_err()
            && claude::native_credential().is_none()
    }

    /// Whether a stored credential and the native store's hold the same login. agy renews its
    /// token in place, so only its refresh token identifies the login. Claude's MCP server logins are
    /// not the account's. Every other provider's credential is compared as written.
    pub fn same_credential(&self, stored: &str, live: &str) -> bool {
        match self {
            Provider::Agy => agy::same_login(stored, live),
            Provider::Claude => claude::same_login(stored, live),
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

    /// Every login `write_native` would replace, with the file it is in if it is in one. An
    /// unreadable store is an error, not an empty one.
    fn native_logins(&self) -> std::io::Result<Vec<(String, Option<std::path::PathBuf>)>> {
        use aas_core::platform;
        let path = match self {
            Provider::Claude => return claude::native_credentials(),
            Provider::Codex => platform::codex_auth_path(),
            Provider::Grok => platform::grok_auth_path(),
            Provider::Pi => platform::pi_auth_path(),
            Provider::Agy => platform::agy_token_path(),
            Provider::Zai | Provider::Kimi | Provider::Cursor => return Ok(Vec::new()),
        };
        match std::fs::read_to_string(&path) {
            Ok(raw) => Ok(vec![(raw, Some(path))]),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    }

    fn stored_logins(&self) -> anyhow::Result<Vec<native_owner::Candidate>> {
        Ok(aas_core::store::AccountStore::open_default()
            .list(Some(self.id()))?
            .into_iter()
            .filter_map(|account| {
                Some(native_owner::Candidate {
                    secret: aas_core::secure_store::get_secret(self.id(), &account.name)?,
                    // Only a live lookup proves it: `.claude.json` in a profile's home survives a
                    // new login or load and can name the previous owner.
                    owner: None,
                    name: account.name,
                })
            })
            .collect())
    }

    /// Before the native login is replaced, save it to the account it belongs to if that account
    /// holds an older copy, and return the account's name. An error means it would be lost.
    async fn keep_native_login(&self, target: &str) -> anyhow::Result<Option<String>> {
        use aas_core::secure_store::{get_secret, set_secret};
        // A long-lived Claude token never goes to the native store, so nothing is replaced.
        if *self == Provider::Claude
            && get_secret(self.id(), target).is_some_and(|raw| claude::is_long_lived(&raw))
        {
            return Ok(None);
        }
        let read = || {
            self.native_logins().map_err(|error| {
                anyhow::anyhow!(
                    "could not read the current {} login, which switching would replace; nothing \
                     was changed: {error}",
                    self.id()
                )
            })
        };
        let native = read()?;
        let stored = self.stored_logins()?;

        let mut candidates = stored.clone();
        let mut owners = Vec::new();
        for (raw, _) in &native {
            owners.push(if native_owner::needs_lookup(*self, raw, &stored) {
                claude::login_owner(raw).await
            } else {
                None
            });
        }
        if owners.iter().any(Option::is_some) {
            for candidate in &mut candidates {
                candidate.owner = claude::login_owner(&candidate.secret).await;
            }
            // Agents renew their logins without aas's lock, and asking took a while.
            if read()? != native || self.stored_logins()? != stored {
                anyhow::bail!(
                    "a {} login was renewed while aas looked up its owner. Nothing was changed; \
                     try again",
                    self.id()
                );
            }
        }

        // Settle every login before writing any, so that a refusal changes nothing.
        let mut saves: Vec<(String, String)> = Vec::new();
        for ((raw, path), owner) in native.iter().zip(&owners) {
            match native_owner::decide(*self, raw, owner.as_ref(), &candidates) {
                native_owner::Verdict::Safe => {}
                native_owner::Verdict::SaveTo(name) => {
                    let mut secret = raw.clone();
                    if let Some(candidate) = candidates.iter_mut().find(|c| c.name == name) {
                        // The rest stays in the native store, and the account has its own.
                        if *self == Provider::Claude {
                            secret = claude::with_login(&candidate.secret, raw);
                        }
                        candidate.secret.clone_from(&secret);
                    }
                    saves.retain(|(earlier, _)| *earlier != name);
                    saves.push((name, secret));
                }
                native_owner::Verdict::Unknown(reason) => {
                    let unchecked = (*self == Provider::Claude && reason == native_owner::NO_OWNER)
                        .then(|| unchecked_owner(owner.as_ref(), &candidates))
                        .flatten();
                    if reason == native_owner::NO_OWNER && unchecked.is_none() {
                        if let Some((email, load)) = self.new_login(raw, owner.as_ref()).await? {
                            anyhow::bail!(
                                "switching would replace the current {} login ({email}), which is \
                                 not stored in aas yet. Nothing was changed. If you no longer \
                                 need it, {}. Otherwise store it first, then switch again: {load}",
                                self.id(),
                                Self::give_up(path.as_deref())
                            )
                        }
                    }
                    anyhow::bail!(
                        "switching would replace the current {} login, and aas could not tell \
                         whose it is: {}. Nothing was changed. {}",
                        self.id(),
                        unchecked.as_deref().unwrap_or(reason),
                        self.way_out(raw, path.as_deref()).await
                    )
                }
            }
        }
        let mut names = Vec::new();
        for (name, raw) in saves {
            set_secret(self.id(), &name, &raw).map_err(|error| {
                anyhow::anyhow!(
                    "could not save the current {0} login to {0}/{name}; nothing was switched: \
                     {error}",
                    self.id()
                )
            })?;
            names.push(name);
        }
        Ok((!names.is_empty()).then(|| names.join(", ")))
    }

    /// If the agent's own CLI is, or for Claude may be, signed in to `account` and aas would have no
    /// copy of that login without it: how to give the login up. `aas remove` leaves it there, and a
    /// switch would refuse to replace it.
    pub fn left_after_removing(&self, account: &str) -> Option<String> {
        let (own, others): (Vec<_>, Vec<_>) = self
            .stored_logins()
            .ok()?
            .into_iter()
            .partition(|candidate| candidate.name == account);
        let unowned = |raw: &str, candidates: &[native_owner::Candidate]| {
            native_owner::decide(*self, raw, None, candidates)
                == native_owner::Verdict::Unknown(native_owner::NO_OWNER)
        };
        // Claude's own renewal leaves nothing that tells whose the login is, except that the
        // account was switched to. A long-lived token never gets there.
        let may_be_renewed = *self == Provider::Claude
            && own.iter().any(|own| !claude::is_long_lived(&own.secret))
            && aas_core::store::AccountStore::open_default()
                .get_active(self.id())
                .is_ok_and(|active| active.as_deref() == Some(account));
        self.native_logins()
            .ok()?
            .iter()
            .find(|(raw, _)| unowned(raw, &others) && (may_be_renewed || !unowned(raw, &own)))
            .map(|(_, path)| Self::give_up(path.as_deref()))
    }

    /// How to go on without a native login. Moving the file can be undone and, unlike `logout`,
    /// does not go through a shim, which would sign out the active account instead. Only Claude's
    /// Keychain item has no file.
    fn give_up(path: Option<&std::path::Path>) -> String {
        match path {
            Some(path) => format!("move this file aside: {}", path.display()),
            None => {
                // The logout may clear the file too, and its login can be another one.
                let file = aas_core::platform::claude_credentials_path();
                let first = if file.exists() {
                    format!("first move this file aside: {}, then ", file.display())
                } else {
                    String::new()
                };
                // Not `claude auth status` to see whose it is: it can name the account before.
                format!(
                    "{first}sign out for good with: {} auth logout",
                    Self::native_claude()
                )
            }
        }
    }

    /// Runs Claude Code on its own login from this shell, except on Windows. After `aas export` or inside
    /// `aas exec`, a plain `claude auth logout` would sign out that stored account instead, and
    /// revoke its login. A config folder the user chose holds the login meant here, so it stays.
    fn native_claude() -> String {
        let is_set = |name: &str| std::env::var_os(name).is_some_and(|value| !value.is_empty());
        let mut command = String::new();
        if !is_set("CLAUDE_CONFIG_DIR")
            || aas_core::platform::inherits_managed_home("CLAUDE_CONFIG_DIR")
        {
            command.push_str(" -u CLAUDE_CONFIG_DIR");
        }
        for name in Provider::Claude.credential_env() {
            if is_set(&name) {
                command.push_str(&format!(" -u {name}"));
            }
        }
        format!("env{command} AAS_SHIM=1 claude")
    }

    /// How to start Claude Code on its own login. A plain `claude` would start, and renew, a stored
    /// account inside `aas exec` or through a shim. Windows has no `env` command.
    fn start_native_claude() -> String {
        if !cfg!(windows) {
            format!("start `{}`", Self::native_claude())
        } else if aas_core::platform::inherits_managed_home("CLAUDE_CONFIG_DIR") {
            "unset CLAUDE_CONFIG_DIR, start `claude`".to_string()
        } else {
            "start `claude`".to_string()
        }
    }

    /// The email of a native login that is certainly none of the stored accounts', and the command
    /// that stores it. `None` if one of them may be its owner or `aas load` would not store it.
    async fn new_login(
        &self,
        raw: &str,
        owner: Option<&native_owner::Owner>,
    ) -> anyhow::Result<Option<(String, String)>> {
        if !self.is_loadable(raw).await {
            return Ok(None);
        }
        let email = match (self, owner) {
            (Provider::Claude, owner) => owner.map(|owner| owner.email.clone()),
            _ => self.current_email().await,
        };
        // It is printed, and whatever the credential holds must not reach the terminal raw.
        let Some(email) = email.filter(|email| !email.contains(char::is_control)) else {
            return Ok(None);
        };
        for account in aas_core::store::AccountStore::open_default().list(Some(self.id()))? {
            let Some(recorded) = account.email else {
                return Ok(None);
            };
            if recorded.eq_ignore_ascii_case(&email)
                && !self.is_someone_elses(&account.name, raw).await
            {
                return Ok(None);
            }
        }
        let load = self.load_command(Some(&email));
        Ok(Some((email, load)))
    }

    /// How `live` relates to the login stored for `account`: one email can have several Codex
    /// workspaces or Claude organizations, so the same email does not make it the same account.
    pub async fn relation(&self, account: &str, live: &str) -> Relation {
        self.relate(account, live, false).await
    }

    /// The same for a sign-in that was just made in the current home.
    pub async fn relation_of_sign_in(&self, account: &str, live: &str) -> Relation {
        self.relate(account, live, true).await
    }

    async fn relate(&self, account: &str, live: &str, signed_in: bool) -> Relation {
        let Some(stored) = aas_core::secure_store::get_secret(self.id(), account) else {
            return Relation::Same; // nothing to lose
        };
        if stored == live {
            return Relation::Same;
        }
        let relation = native_owner::relation(*self, live, &stored);
        if *self != Provider::Claude || relation == Relation::Same {
            return relation;
        }
        if claude::is_long_lived(live) != claude::is_long_lived(&stored) {
            return Relation::OtherWorkspace;
        }
        claude::relation(account, live, &stored, signed_in).await
    }

    /// For an account without a login, which loses nothing to any: how `live` relates to the one it
    /// had, as far as that was noted. `None` if the account has a login.
    pub async fn relation_to_former(&self, account: &str, live: &str) -> Option<Relation> {
        let stored = aas_core::secure_store::get_secret(self.id(), account);
        if stored
            .as_deref()
            .is_some_and(|stored| !self.is_signed_out(stored))
        {
            return None;
        }
        let places = match self {
            Provider::Claude => (
                claude::login_owner(live)
                    .await
                    .map(|owner| owner.organization),
                claude::noted_organization(account),
            ),
            Provider::Codex => {
                let workspace = |raw: &str| {
                    let document = serde_json::from_str(raw).ok()?;
                    codex::codex_account_id(&document)
                };
                (workspace(live), stored.as_deref().and_then(workspace))
            }
            Provider::Grok => (None, None),
            // One email is one account there.
            _ => return Some(Relation::Same),
        };
        Some(match places {
            (Some(live), Some(former)) if live == former => Relation::Same,
            (Some(_), Some(_)) => Relation::OtherWorkspace,
            _ => Relation::Unknown,
        })
    }

    /// Whether `live` is what the CLI leaves behind when signed out: no login to store.
    pub fn is_signed_out(&self, live: &str) -> bool {
        native_owner::is_signed_out(*self, live)
    }

    /// Whether `account` holds more than one sign-in, as a Grok file can.
    pub fn has_several_logins(&self, account: &str) -> bool {
        aas_core::secure_store::get_secret(self.id(), account)
            .is_some_and(|stored| native_owner::holds_several(*self, &stored))
    }

    /// Whether the credential `raw` holds sign-ins that can be of more than one owner.
    pub fn has_several_owners(&self, raw: &str) -> bool {
        native_owner::has_several_owners(*self, raw)
    }

    /// Whether `live` is certainly of another email than `email`. Claude's credential does not name
    /// its own, so it is asked for; `relation` compares those the other credentials name.
    pub async fn is_of_other_email(&self, live: &str, email: &str) -> bool {
        *self == Provider::Claude
            && claude::login_owner(live)
                .await
                .is_some_and(|owner| !owner.email.eq_ignore_ascii_case(email))
    }

    /// Whether `account` holds an API key or a long-lived token, which signing in would replace and
    /// nobody could get back by signing in.
    pub fn has_key(&self, account: &str) -> bool {
        aas_core::secure_store::get_secret(self.id(), account)
            .is_some_and(|stored| native_owner::is_key(*self, &stored))
    }

    pub(crate) async fn is_someone_elses(&self, account: &str, live: &str) -> bool {
        matches!(
            self.relation(account, live).await,
            Relation::OtherWorkspace | Relation::OtherPerson
        )
    }

    /// The command that stores the current native login under a name no account has.
    fn load_command(&self, email: Option<&str>) -> String {
        let store = aas_core::store::AccountStore::open_default();
        let name = aas_core::naming::derive_account_name(email, self.id());
        // A leading dash would be read as an option.
        let free = !name.starts_with('-')
            && matches!(store.get_by_name(&name), Ok(None))
            && store.validate_account_identity(self.id(), &name).is_ok();
        let name = if free {
            aas_core::naming::shell_arg(&name)
        } else {
            "<new-name>".into()
        };
        format!("aas load {} {name}", self.id())
    }

    /// After the first account of a provider was added: the command that stores the login its CLI
    /// was already using, which `aas switch` would otherwise refuse to replace. Best effort.
    pub async fn load_before_first_switch(&self, added: &str) -> Option<String> {
        let accounts = aas_core::store::AccountStore::open_default()
            .list(Some(self.id()))
            .ok()?;
        let [account] = accounts.as_slice() else {
            return None;
        };
        if account.name != added {
            return None;
        }
        let stored = self.stored_logins().ok()?;
        let native = self.native_logins().ok()?;
        let (raw, _) = native.iter().find(|(raw, _)| {
            native_owner::decide(*self, raw, None, &stored)
                == native_owner::Verdict::Unknown(native_owner::NO_OWNER)
        })?;
        if !self.is_loadable(raw).await {
            return None;
        }
        let email = self.current_email().await;
        // Claude's credential does not say that it is another login of the same person. The other
        // providers' do, and were compared above.
        let same = |email: &String| {
            let added = account.email.as_deref();
            added.is_some_and(|added| added.eq_ignore_ascii_case(email))
        };
        if *self == Provider::Claude
            && email.as_ref().is_some_and(same)
            && !self.is_someone_elses(added, raw).await
        {
            return None;
        }
        Some(self.load_command(email.as_deref()))
    }

    /// Whether `aas load` would store this very login, not one from another place.
    async fn is_loadable(&self, raw: &str) -> bool {
        self.loadable_credential().await.is_some_and(|live| {
            matches!(
                (
                    serde_json::from_str::<serde_json::Value>(&live),
                    serde_json::from_str::<serde_json::Value>(raw),
                ),
                (Ok(live), Ok(raw)) if live == raw
            )
        })
    }

    /// What to do about a login whose owner is unknown. `aas load` helps only when it would store
    /// this very login rather than one from the environment or from another place.
    async fn way_out(&self, raw: &str, path: Option<&std::path::Path>) -> String {
        let id = self.id();
        if let Some(name) = self
            .credential_env()
            .into_iter()
            .find(|name| std::env::var(name).is_ok_and(|value| !value.is_empty()))
        {
            return format!("{name} is set and hides that login from aas; unset it and try again.");
        }
        let loadable = self.is_loadable(raw).await;
        match path {
            Some(path) if !loadable => format!(
                "It is in {}; move that file aside to go ahead.",
                path.display()
            ),
            _ => {
                let expired =
                    *self == Provider::Claude && claude::is_expired_at(raw, common::now_ms());
                format!(
                    "{}; if you no longer need it, {}; otherwise: aas load {id} <new-name>",
                    // Storing it over an account could replace a newer login with an expired one.
                    if expired {
                        format!(
                            "It has expired, so its owner cannot be looked up: {} once to renew it \
                             and try again",
                            Self::start_native_claude()
                        )
                    } else {
                        format!(
                            "If you know it is a stored account's, keep it with: aas load {id} \
                             <account>"
                        )
                    },
                    Self::give_up(path)
                )
            }
        }
    }

    /// Make `account` the active credential for this provider (writes native store + marker).
    /// Returns the account the replaced native login was saved to, when that held an older copy.
    pub async fn switch_to(&self, account: &str) -> anyhow::Result<Option<String>> {
        let _lock = self.lifecycle_lock().await.map_err(anyhow::Error::msg)?;
        if aas_core::secure_store::get_secret(self.id(), account).is_none()
            && *self != Provider::Cursor
        {
            anyhow::bail!(
                "No credentials stored for {}/{account}. Use 'aas load' first.",
                self.id()
            );
        }
        let saved = self.keep_native_login(account).await?;
        self.write_native(account).await?;
        Ok(saved)
    }

    pub fn logins_before_sign_in(&self, account: &str) -> LoginsBefore {
        let own: Vec<_> = self
            .stored_logins()
            .unwrap_or_default()
            .into_iter()
            .filter(|candidate| candidate.name == account)
            .collect();
        let is_own = |raw: &str| {
            !matches!(
                native_owner::decide(*self, raw, None, &own),
                native_owner::Verdict::Unknown(_)
            )
        };
        LoginsBefore {
            own_native: self
                .native_logins()
                .ok()
                .filter(|native| native.iter().all(|(raw, _)| is_own(raw))),
            stored: aas_core::secure_store::get_secret(self.id(), account),
        }
    }

    /// Complete a new sign-in to `account`, which was made in an empty home: keep the MCP server
    /// logins it had, and with `update` give the native store its login as well. The sign-in
    /// replaced what was there before if that was the account's own. Anything else is kept as in a
    /// switch, and the account it was saved to is returned.
    pub async fn finish_sign_in(
        &self,
        account: &str,
        before: LoginsBefore,
        update: bool,
    ) -> anyhow::Result<Option<String>> {
        use aas_core::secure_store::{get_secret, set_secret};
        let _lock = self.lifecycle_lock().await.map_err(anyhow::Error::msg)?;
        let store = aas_core::store::AccountStore::open_default();
        let active = store.get_active(self.id())?;
        if *self == Provider::Claude {
            if let (Some(signed_in), Some(earlier)) =
                (get_secret(self.id(), account), &before.stored)
            {
                let complete =
                    claude::with_current_mcp_logins(&signed_in, std::slice::from_ref(earlier));
                if complete != signed_in {
                    set_secret(self.id(), account, &complete)?;
                }
            }
        }
        if !update {
            return Ok(None);
        }
        let replaced = match before.own_native {
            Some(own) => self.native_logins().is_ok_and(|now| now == own),
            None => false,
        };
        let saved = if replaced {
            None
        } else {
            self.keep_native_login(account).await?
        };
        self.write_native(account).await?;
        // This is no switch: `aas exec` and the shims keep the account they use.
        if active.as_deref() != Some(account) {
            store.restore_active(self.id(), active.as_deref())?;
        }
        Ok(saved)
    }

    async fn write_native(&self, account: &str) -> anyhow::Result<()> {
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
        let mut outcome = self.renew(account).await;
        if outcome.needs_relogin && !advises(&outcome.message) {
            outcome.message.push_str(&format!(
                ". Sign in again: aas login {} {}",
                self.id(),
                aas_core::naming::shell_arg(account)
            ));
        }
        outcome
    }

    async fn renew(&self, account: &str) -> RefreshOutcome {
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
    fn advised_commands_keep_quoted_names_whole() {
        for name in [
            "work",
            "A. Work",
            "a`b",
            "it's. mine",
            "say \"hi\". ok",
            "x\\. y",
            "a aas b",
        ] {
            let name = aas_core::naming::shell_arg(name);
            let refresh = format!("aas refresh {name}");
            let login = format!("aas login codex {name}");
            let message = format!("expired. Renew it with `{refresh}`; or sign in again: {login}");
            assert_eq!(advised_commands(&message), [&refresh, &login]);
            assert_eq!(
                advised_commands(&format!("{message}. Then go on.")),
                [&refresh, &login]
            );
            assert!(advises(&message));
        }
        assert!(!advises("the aas login failed; aas could not refresh it"));
        assert!(!advises("Renew it with `aas refresh work`"));
    }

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
    fn a_failed_claude_lookup_is_named_as_the_reason() {
        let owner = || native_owner::Owner {
            email: "a@example.com".into(),
            organization: "o1".into(),
        };
        let account = |name: &str, secret: &str, owner| native_owner::Candidate {
            name: name.into(),
            secret: secret.into(),
            owner,
        };
        let login = r#"{"claudeAiOauth":{"accessToken":"a","refreshToken":"r","expiresAt":1}}"#;
        let work = account("work", login, None);
        let home = account("home", login, Some(owner()));
        assert!(unchecked_owner(None, std::slice::from_ref(&home)).is_some());
        let reason = unchecked_owner(Some(&owner()), &[work, home.clone()]).unwrap();
        assert!(
            reason.contains("work") && !reason.contains("home"),
            "{reason}"
        );
        assert_eq!(unchecked_owner(Some(&owner()), &[home]), None);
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
