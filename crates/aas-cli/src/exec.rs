//! `exec`/`e` and `proxy` commands. Mirrors asx cli.ts exec (735-957) + proxy (677-729).
//! Same-provider runs inject the profile home + shared-state symlinks; cross-provider runs
//! spin up the local aas proxy and point the agent binary at it.

use aas_core::execargs::{parse_exec_args, take_pick_mode, PickMode};
use aas_core::model::ProfileType;
use aas_core::naming::{
    is_known_provider, normalize_provider, normalize_provider_key, profile_home,
    safe_profile_dir_name,
};
use aas_core::store::AccountStore;
use aas_core::{codex_hooks, platform, secure_store, share};
use aas_providers::get_adapter;
use aas_proxy::{
    inject_proxy_endpoint, start_proxy, Credential, CredentialRefresher, ProxyStartOptions,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub(crate) mod carry;
mod codex_daemon;

/// Lets the proxy renew a credential the upstream rejected with 401 mid-session. `accounts` are in
/// the proxy's credential order: the target account, then the fallbacks.
///
/// The stored credential is refreshed if it has expired (under the provider's lifecycle lock, so
/// other aas processes do not refresh it at the same time) and then read back, which also picks up
/// a token another process rotated since this session started.
fn store_refresher(provider: String, accounts: Vec<String>) -> CredentialRefresher {
    std::sync::Arc::new(move |index| {
        let provider = provider.clone();
        let account = accounts.get(index).cloned();
        Box::pin(async move {
            let account = account?;
            if let Some(adapter) = get_adapter(&provider) {
                let _ = adapter.refresh_if_expired(&account).await;
            }
            secure_store::get_secret(&provider, &account).map(|raw| Credential {
                raw: Some(raw),
                api_key: None,
            })
        })
    })
}

fn check_refresh(
    outcome: Option<aas_providers::RefreshOutcome>,
    account: &str,
) -> anyhow::Result<()> {
    if let Some(outcome) = outcome {
        if !outcome.ok {
            if aas_providers::advises(&outcome.message) {
                anyhow::bail!("Cannot run {account}: {}", outcome.message);
            }
            anyhow::bail!(
                "Cannot run {account}: {}. Run `aas refresh {} --no-login` to diagnose.",
                outcome.message,
                aas_core::naming::shell_arg(account)
            );
        }
    }
    Ok(())
}

struct AgentSpec {
    bin: &'static str,
    home_env: &'static str,
    file: &'static str,
    bypass: &'static [&'static str],
    stub: Option<&'static str>,
}

fn agent_spec(provider: &str) -> Option<AgentSpec> {
    let key = if provider.contains("claude") {
        "claude"
    } else {
        provider
    };
    match key {
        "codex" => Some(AgentSpec {
            bin: "codex",
            home_env: "CODEX_HOME",
            file: "auth.json",
            bypass: &[
                "--dangerously-bypass-approvals-and-sandbox",
                "--dangerously-bypass-hook-trust",
            ],
            stub: None,
        }),
        "claude" => Some(AgentSpec {
            bin: "claude",
            home_env: "CLAUDE_CONFIG_DIR",
            file: ".credentials.json",
            bypass: &["--dangerously-skip-permissions"],
            stub: Some("{\"claudeAiOauth\":{\"accessToken\":\"aas-proxy-dummy\"}}"),
        }),
        "grok" => Some(AgentSpec {
            bin: "grok",
            home_env: "GROK_HOME",
            file: "auth.json",
            bypass: &["--dangerously-skip-permissions"],
            stub: None,
        }),
        "pi" => Some(AgentSpec {
            bin: "pi",
            home_env: "PI_CODING_AGENT_DIR",
            file: "auth.json",
            bypass: &[],
            stub: Some("{}"),
        }),
        // agy has no home variable of its own: a profile home is handed to it as `$HOME`.
        "agy" => Some(AgentSpec {
            bin: "agy",
            home_env: platform::AGY_HOME_ENV,
            file: aas_core::naming::AGY_TOKEN_FILE,
            bypass: &["--dangerously-skip-permissions"],
            stub: None,
        }),
        _ => None,
    }
}

/// The native CLI `aas exec` launches for `provider`, if it has one.
pub(crate) fn agent_bin(provider: &str) -> Option<&'static str> {
    agent_spec(provider).map(|spec| spec.bin)
}

/// The environment variable naming the native CLI's home directory for `provider`.
pub(crate) fn agent_home_env(provider: &str) -> Option<&'static str> {
    agent_spec(provider).map(|spec| spec.home_env)
}

/// Set by a shim to the absolute CLI it resolved at install time.
pub(crate) const SHIM_BIN_ENV: &str = "AAS_SHIM_BIN";

/// Set by a shim to stop `aas exec` re-entering it through PATH.
pub(crate) const SHIM_GUARD_ENV: &str = "AAS_SHIM";

/// The recorded path, when it can still stand in for `bin`.
///
/// The variable describes one launch, so a nested `aas exec` that targets another agent must not
/// inherit it: only a path that still names this agent's binary is usable.
fn shim_bin_override(recorded: Option<PathBuf>, bin: &str) -> Option<PathBuf> {
    let path = recorded?;
    (path.file_name() == Some(std::ffi::OsStr::new(bin)) && path.is_file()).then_some(path)
}

/// The program to spawn for `spec`.
///
/// The shim's recorded path wins over looking `spec.bin` up on `PATH` again. That lookup finds
/// whatever sits ahead of the shim, so a third-party wrapper around the same CLI (cmux wraps
/// `codex` to inject its hook flags) runs a second time and contributes its arguments twice —
/// which the agent rejects: "'--dangerously-bypass-hook-trust' cannot be used multiple times".
///
/// A direct `aas exec` (not through the shim) also runs the installed shim's pin when there is
/// one, so it runs the same CLI `aas update` updates. Without that, a second install earlier on
/// `PATH` (Codex standalone in `~/.local/bin` beside an npm copy) is what sessions ran while
/// `aas update` kept updating the pinned one.
fn agent_program(spec: &AgentSpec) -> PathBuf {
    shim_bin_override(std::env::var_os(SHIM_BIN_ENV).map(PathBuf::from), spec.bin)
        .or_else(|| crate::shim::pinned_binary(spec.bin))
        .unwrap_or_else(|| platform::native_agent_program(spec.bin))
}

fn agents_dir() -> PathBuf {
    platform::profiles_dir().join(".agents")
}

/// The agent home for a standalone proxy, and the lock that marks it as in use.
///
/// The home holds the running proxy's address, so no two proxies may share one. It also keeps the
/// agent's sessions, so it is not made anew each time: a proxy takes the first free one.
fn claim_proxy_home(provider: &str, name: &str) -> std::io::Result<(PathBuf, std::fs::File)> {
    let account = safe_profile_dir_name(provider, name);
    let mut home = PathBuf::from(&account);
    let mut number = 1;
    loop {
        let lock = aas_core::keyed_lock::open("proxy-home", &home.to_string_lossy())?;
        if aas_core::keyed_lock::try_exclusive(&lock)? {
            return Ok((agents_dir().join(home), lock));
        }
        number += 1;
        home = Path::new(&format!("proxy-{number}")).join(&account);
    }
}

fn cross_session_home(provider: &str, name: &str) -> PathBuf {
    let id = uuid::Uuid::new_v4();
    agents_dir()
        .join("sessions")
        .join(format!("{}-{}", safe_profile_dir_name(provider, name), id))
}

fn remove_cross_home(dir: &Path) {
    // Refuse to delete anything not strictly under <profiles>/.agents/sessions/.
    let sessions = agents_dir().join("sessions");
    let under = match (dir.canonicalize(), sessions.canonicalize()) {
        (Ok(d), Ok(s)) => d.starts_with(&s) && d != s,
        _ => dir.starts_with(&sessions),
    };
    if under {
        for attempt in 0..5 {
            match std::fs::remove_dir_all(dir) {
                Ok(()) => break,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                Err(_) if attempt < 4 => {
                    std::thread::sleep(std::time::Duration::from_millis(20 * (attempt + 1)));
                }
                Err(_) => break,
            }
        }
    }
}

#[cfg(unix)]
fn ensure_700(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::create_dir_all(dir);
    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
}
#[cfg(not(unix))]
fn ensure_700(dir: &Path) {
    let _ = std::fs::create_dir_all(dir);
}

#[cfg(unix)]
fn set_0600(p: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600));
}
#[cfg(not(unix))]
fn set_0600(_p: &Path) {}

/// Why a system profile cannot run. The login in its place may be this account's own, renewed
/// since by the CLI, so say what `aas switch` does with it.
fn not_current_message(provider: &str, account: &str, signed_in: bool) -> String {
    let name = aas_core::naming::shell_arg(account);
    let base = format!(
        "{provider}/{account} is a system profile but is not current in system. Run: aas switch {name}"
    );
    if !signed_in {
        return base;
    }
    format!(
        "{base}\nThat replaces the {provider} login on this machine. It is saved to its own account first; if aas cannot tell whose it is, nothing is switched."
    )
}

fn seed_agent_home(provider_key: &str, dir: &Path) {
    if provider_key == "agy" {
        seed_agy_onboarding(dir);
        return;
    }
    if provider_key != "claude" {
        return;
    }
    let p = dir.join(".claude.json");
    let current = match std::fs::read_to_string(&p) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        // The file is there but unreadable: replacing it would lose the real config.
        Err(_) => return,
    };
    if let Some(seeded) = claude_onboarding_seed(current.as_deref()) {
        let _ = secure_store::write_restricted_file(&p, &seeded);
    }
}

/// The `.claude.json` to write so Claude skips its onboarding, or `None` to leave the file alone.
///
/// Claude rewrites this file constantly, and a restore starts many Claude panes at once. A
/// read-modify-write here races those writes: a plain truncating write that lands just after
/// Claude's own has left `{"hasCompletedOnboarding":true}` over the head of the real config,
/// which Claude then set aside as corrupted, losing every folder trust. So: never write when the
/// flag is already set, never replace a file that does not parse (it may be mid-write), and
/// let the caller replace the file atomically.
pub(crate) fn claude_onboarding_seed(current: Option<&str>) -> Option<String> {
    let mut json = match current {
        None => serde_json::json!({}),
        Some(text) if text.trim().is_empty() => return None,
        Some(text) => serde_json::from_str::<serde_json::Value>(text).ok()?,
    };
    let obj = json.as_object_mut()?;
    if obj.get("hasCompletedOnboarding") == Some(&serde_json::Value::Bool(true)) {
        return None;
    }
    obj.insert(
        "hasCompletedOnboarding".into(),
        serde_json::Value::Bool(true),
    );
    serde_json::to_string(&json).ok()
}

/// Carry the user's finished agy onboarding into a profile, so its first start does not walk
/// through the theme and sign-in wizard again. Only a profile that has no record of its own gets
/// one; best effort.
fn seed_agy_onboarding(home: &Path) {
    const ONBOARDING: &str = ".gemini/antigravity-cli/cache/onboarding.json";
    let here = home.join(ONBOARDING);
    if here.exists() {
        return;
    }
    let Ok(raw) = std::fs::read_to_string(platform::home_dir().join(ONBOARDING)) else {
        return;
    };
    if let Some(parent) = here.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if std::fs::write(&here, raw).is_ok() {
        set_0600(&here);
    }
}

/// Give a Codex profile home the hook trust already granted to the system config it shares.
/// Best effort: on any failure Codex simply falls back to its interactive trust prompt.
fn seed_codex_hook_trust(provider_key: &str, home: &Path) {
    if provider_key != "codex" {
        return;
    }
    let Some(system_home) = platform::system_home_for("codex") else {
        return;
    };
    let _ = codex_hooks::seed_profile_hook_trust(
        &system_home.join("config.toml"),
        &home.join("config.toml"),
        &platform::profiles_dir(),
    );
}

pub(crate) fn claude_long_lived_token(raw: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(raw).ok()?;
    if v.get("type").and_then(|t| t.as_str()) == Some("claude-code-oauth-token") {
        return v.get("token").and_then(|t| t.as_str()).map(String::from);
    }
    None
}

/// Environment variables that carry a credential, for a provider or for aas itself. A program aas
/// starts gets the ones it needs from aas, never another account's from the surrounding session.
pub(crate) const CREDENTIAL_ENV: &[&str] = &[
    "AAS_AGY_TOKEN_JSON",
    "AAS_CLAUDE_CODE_OAUTH_TOKEN",
    "AAS_VAULT_PASSPHRASE",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "OPENAI_API_KEY",
    "OPENAI_ORG_ID",
    "XAI_API_KEY",
    "GROK_API_KEY",
    "GROK_KEY",
    "ZAI_API_KEY",
    "ZAI_KEY",
    "AAS_ZAI_API_KEY",
    "KIMI_API_KEY",
    "KIMI_KEY",
    "MOONSHOT_API_KEY",
    "MOONSHOT_KEY",
    "AAS_KIMI_API_KEY",
    "PI_AUTH_JSON",
    // agy signs in with these ahead of its own credential.
    "GEMINI_API_KEY",
    "AGY_ADC_AUTH",
    "CURSOR_ACCESS_TOKEN",
    "AAS_PROXY_API_KEY",
];

fn scrub_inherited_credentials(env: &mut HashMap<String, String>) {
    const TARGETS: &[&str] = &[
        "ANTHROPIC_BASE_URL",
        "OPENAI_BASE_URL",
        "CLAUDE_CONFIG_DIR",
        "CODEX_HOME",
        "GROK_HOME",
        "PI_CODING_AGENT_DIR",
    ];
    for key in CREDENTIAL_ENV.iter().chain(TARGETS) {
        env.remove(*key);
    }
}

/// The API host recorded for a backend account. Kimi's platforms issue keys that are not
/// interchangeable, so the proxy must call the same host the key was validated against. The
/// stored value is untrusted (a hand-edited `accounts.json` or an imported bundle can set it), so
/// it is mapped onto the provider's known hosts and an unknown host stops the launch.
fn account_endpoint(
    store: &AccountStore,
    provider: &str,
    name: &str,
) -> anyhow::Result<Option<String>> {
    let stored = store
        .get(provider, name)
        .ok()
        .flatten()
        .and_then(|record| record.endpoint().map(str::to_string));
    Ok(aas_providers::trusted_endpoint_base(provider, stored.as_deref())?.map(str::to_string))
}

/// The credential in the provider's native store, if the adapter can read one.
async fn native_credential(provider: &str) -> Option<String> {
    match get_adapter(provider) {
        Some(p) => p.native_credential().await,
        None => None,
    }
}

/// Where a system profile runs.
pub(crate) enum SystemRun {
    /// In the provider's default home, whose login (this one) is the account's.
    Native(Option<String>),
    /// Under its own home, as an isolated profile does: the machine is on another account.
    OwnHome,
    /// Not at all, and why.
    Refused(String),
}

/// Whether the login on this machine is the account's, another account's, or cannot be told.
///
/// Only a login that is certainly someone else's leaves the stored copy free to be used. If it can
/// be this account's own, renewed since by the CLI, the stored one is out of date, and renewing
/// that could sign the account out everywhere.
pub(crate) async fn system_run(store: &AccountStore, provider: &str, account: &str) -> SystemRun {
    let live = native_credential(provider).await;
    let refused = |signed_in| SystemRun::Refused(not_current_message(provider, account, signed_in));
    let (Some(stored), Some(adapter)) = (
        secure_store::get_secret(provider, account),
        get_adapter(provider),
    ) else {
        return refused(live.is_some());
    };
    let Some(login) = live.as_deref() else {
        return refused(false);
    };
    if adapter.same_credential(&stored, login) {
        return SystemRun::Native(live);
    }
    if adapter.is_signed_out(login) {
        return refused(false);
    }
    if [&stored, login]
        .iter()
        .any(|raw| adapter.has_several_owners(raw))
    {
        return refused(true);
    }
    use aas_providers::Relation;
    match adapter.relation(account, login).await {
        Relation::OtherPerson | Relation::OtherWorkspace => SystemRun::OwnHome,
        Relation::Same => refused(true),
        // Without a network, or once the stored login has expired, the login may still be the very
        // one stored for another account, with another email.
        Relation::NotTold | Relation::Unknown => {
            let accounts = store.list(Some(provider)).unwrap_or_default();
            let email = |name: &str| {
                let record = accounts.iter().find(|a| a.name == name)?;
                record.email.as_ref().map(|email| email.to_lowercase())
            };
            let own = email(account);
            let of_another = accounts.iter().filter(|a| a.name != account).any(|other| {
                secure_store::get_secret(provider, &other.name)
                    .is_some_and(|raw| adapter.same_credential(&raw, login))
                    && matches!((&own, email(&other.name)), (Some(own), Some(other)) if *own != other)
            });
            // The stored login cannot be asked for once it has expired, but its email was recorded.
            // Without a note of its organization that may be one set by hand, for another login.
            let noted = accounts
                .iter()
                .any(|a| a.name == account && a.known_organization().is_some());
            let of_another = of_another
                || match &own {
                    Some(own) if noted => adapter.is_of_other_email(login, own).await,
                    _ => false,
                };
            if of_another {
                SystemRun::OwnHome
            } else {
                refused(true)
            }
        }
    }
}

/// Make an account's own home ready to run its agent in.
pub(crate) fn prepare_profile_home(account: &aas_core::AccountRecord) -> PathBuf {
    let provider = normalize_provider_key(&account.provider);
    let home = profile_home(&account.provider, &account.name);
    ensure_700(&home);
    seed_agent_home(&provider, &home);
    share::link_shared_state(&account.provider, &home, false, account.share.as_deref());
    // After the symlinks exist: a shared Codex config.toml is trusted per config *path*,
    // so a fresh (or renamed) profile would re-prompt "Hooks need review" without this.
    seed_codex_hook_trust(&provider, &home);
    if cfg!(windows) {
        // A hard-linked file is another file once it has been replaced, as by the line
        // above or by the session: join the two again now, and when the session ends.
        share::link_shared_state(&account.provider, &home, false, account.share.as_deref());
    }
    // Codex resolves its package root from CODEX_HOME, so `codex update` run inside a
    // session would install into this profile alone and repoint the shared launcher at it.
    share::link_codex_package_root(&provider, &home);
    // An agy profile is the agent's whole home directory, so it has to carry the user's.
    share::link_home_overlay(&account.provider, &home);
    home
}

/// Is this account's credential the one the provider's native store already holds?
///
/// Only the native store counts. `aas exec` injects `CLAUDE_CODE_OAUTH_TOKEN` itself, so a shell
/// opened inside one aas-launched agent carries the very token the next launch is about to
/// compare against — and the account would look like the system profile purely because it was
/// launched once already, losing its own home.
pub(crate) async fn is_current_system_profile(provider: &str, name: &str) -> bool {
    let stored = secure_store::get_secret(provider, name);
    let live = native_credential(provider).await;
    matches!((stored, live), (Some(s), Some(l)) if same_credential(provider, &s, &l))
}

/// Whether the login the CLI has is certainly this account's, also if the CLI has renewed it.
pub(crate) async fn is_signed_in_as(provider: &str, name: &str) -> bool {
    let live = native_credential(provider).await;
    let Some((live, adapter)) = live.zip(get_adapter(provider)) else {
        return false;
    };
    // An account without a login is taken for the same by `relation`, as it loses nothing.
    let stored = secure_store::get_secret(provider, name);
    if adapter.is_signed_out(&live) || stored.is_none_or(|stored| adapter.is_signed_out(&stored)) {
        return false;
    }
    let relation = tokio::time::timeout(PICK_TIMEOUT, adapter.relation(name, &live));
    matches!(relation.await, Ok(aas_providers::Relation::Same))
}

/// Whether the login the CLI has may be this account's, also if the CLI has renewed it since it was
/// stored. Not if it is certainly someone else's, or there is none.
pub(crate) async fn may_be_signed_in_as(store: &AccountStore, provider: &str, name: &str) -> bool {
    let live = native_credential(provider).await;
    let Some((live, adapter)) = live.zip(get_adapter(provider)) else {
        return false;
    };
    if adapter.is_signed_out(&live) || (provider == "claude" && claude_noted_another(store, name)) {
        return false;
    }
    let run = tokio::time::timeout(PICK_TIMEOUT, system_run(store, provider, name));
    !matches!(run.await, Ok(SystemRun::OwnHome))
}

/// Whether Claude Code itself wrote down that it is signed in to another account than this one. That
/// also tells once its token has expired, when Anthropic can no longer be asked.
fn claude_noted_another(store: &AccountStore, name: &str) -> bool {
    use aas_core::model::{claude_config_organization, profile_organization};
    let scoped = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|dir| !dir.is_empty());
    let folder = scoped.map_or_else(platform::home_dir, PathBuf::from);
    let config = std::fs::read_to_string(folder.join(".claude.json"));
    let Some((email, organization)) = config.ok().and_then(|c| claude_config_organization(&c))
    else {
        return false;
    };
    let own = profile_organization(name).or_else(|| {
        let account = store.get("claude", name).ok()??;
        let organization = account.known_organization()?.to_string();
        Some((account.email, organization))
    });
    own.is_some_and(|(own_email, own_organization)| {
        own_organization != organization
            || matches!((own_email, email), (Some(own), Some(email)) if !own.eq_ignore_ascii_case(&email))
    })
}

pub(crate) fn same_credential(provider: &str, stored: &str, live: &str) -> bool {
    match get_adapter(provider) {
        Some(adapter) => adapter.same_credential(stored, live),
        None => stored == live,
    }
}

/// `raw`, the caller's own value for a provider home, unless it only names a profile aas handed
/// out.
///
/// `scrub_inherited_credentials` clears every agent home so a parent's profile cannot leak into
/// the child. A system-profile launch installs none of its own, so without this the agent would
/// lose a home the caller had deliberately exported and fall back to the default dot-directory.
fn caller_system_home(raw: Option<String>) -> Option<String> {
    let raw = raw.filter(|v| !v.is_empty())?;
    (!platform::is_managed_home(&platform::expand_home(&raw))).then_some(raw)
}

/// The account a run targets, or an error that says which of the two lookups failed.
fn resolve_target(store: &AccountStore, name: &str) -> anyhow::Result<aas_core::AccountRecord> {
    if let Some(account) = store.resolve_run_target(name)? {
        return Ok(account);
    }
    if let Some(provider) = normalize_provider(name) {
        if store.list(Some(&provider))?.is_empty() {
            anyhow::bail!(
                "No {provider} account is stored yet. Keep the login you already use with: aas load {provider}, or sign in with: aas login {provider} <name>"
            );
        }
        anyhow::bail!(
            "No active account for provider '{provider}'. Name an account, or run: aas switch <account>"
        );
    }
    Err(crate::names::not_found(store, "aas exec", None, name))
}

/// How long `aas exec <provider>` waits for usage before falling back to the active account.
const PICK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);

/// The wait for a provider whose live usage read takes seconds (agy starts its CLI for it). It
/// outlasts that read, so the first pick also fills the snapshot later picks are served from;
/// cutting it short would kill the read and leave every later pick to time out the same way.
const SLOW_PICK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(25);

/// `exec`'s target: an account name runs that account; a provider name auto-picks the account
/// with the best quota pace unless `--pick active` asks for the provider's active account. The
/// `--pick` flag is consumed only for provider targets, so account runs forward it untouched.
async fn resolve_exec_target(
    store: &AccountStore,
    name: &str,
    rest: &[String],
) -> anyhow::Result<(aas_core::AccountRecord, Vec<String>)> {
    crate::names::refuse_mistyped_option(rest)?;
    let (anyway, rest) = take_anyway(rest);
    let rest = rest.as_slice();
    if anyway {
        crate::here::say_anyway(store, name)?;
    }
    if let Some(account) = store.get_by_name(name)? {
        // Whose it is does not matter for an account that was named.
        let place = folder_of(store, &account.provider, anyway)?;
        // The shim names the active account, which nobody chose for this folder.
        let bare = std::env::var_os(SHIM_GUARD_ENV).is_some() && !carry::is_next();
        if bare && (place.is_limited() || place.leaves_out(&account.name).is_some()) {
            let place = place_of(store, &account.provider, anyway, rest)?;
            let spread = crate::sessions::spread() == Some(true);
            let picked =
                pick_in_place(store, &account.provider, &[], &place, anyway, spread, None).await?;
            return Ok((picked.unwrap_or(account), rest.to_vec()));
        }
        place.check(&account.provider, &account.name)?;
        let other = say_nearly_out(store, &account, rest).await?;
        return Ok((other.unwrap_or(account), rest.to_vec()));
    }
    let Some(provider) = normalize_provider(name) else {
        if store.resolve_run_target(name)?.is_none() {
            // `exec wrok claude`: the agent belongs to the command.
            let command = match rest.first() {
                Some(agent) if is_known_provider(agent) => format!("aas exec {{}} {agent}"),
                _ => "aas exec".to_string(),
            };
            return Err(crate::names::not_found(store, &command, None, name));
        }
        return Ok((resolve_target(store, name)?, rest.to_vec()));
    };
    let (mode, rest) = take_pick_mode(rest)?;
    refuse_account_as_argument(store, name, &rest)?;
    let automatic = mode != PickMode::Active;
    let spread = mode == PickMode::Spread || crate::sessions::spread() == Some(true);
    if automatic {
        // Accounts named as `--fallback` are already spoken for; picking one as the primary
        // would make the fallback pool reject it as a duplicate.
        let fallback = parse_exec_args(&rest, false, None)
            .map(|args| args.fallback)
            .unwrap_or_default();
        let place = place_of(store, &provider, anyway, &rest)?;
        // What a question that follows may say itself.
        let mut aside = None;
        if let Some(account) = pick_in_place(
            store,
            &provider,
            &fallback,
            &place,
            anyway,
            spread,
            Some(&mut aside),
        )
        .await?
        {
            let other = of_another_owner(store, &place, &account, &rest, &mut aside).await?;
            carry::say_aside(&mut aside);
            return Ok((other.unwrap_or(account), rest));
        }
        if let Some(active) = store.get_active(&provider)? {
            anyhow::ensure!(
                !(place.leaves_out_owners() && fallback.contains(&active)),
                "No {provider} account {} is left to start with: {active} is the --fallback. Nothing was started.\n  \
                 Name the first one:    aas exec <account> --fallback {active}\n  \
                 Pick among them all:   aas exec {provider} --anyway --fallback {active}",
                crate::here::whose(place.owner())
            );
        }
        // Ranking gave no answer and there is no active account to fall back on (an interactive
        // login does not make one): run an account rather than refuse.
        if store.get_active(&provider)?.is_none() {
            let mut accounts = store.list(Some(&provider))?;
            accounts.retain(|account| {
                !account.hidden
                    && !fallback.contains(&account.name)
                    && place.leaves_out(&account.name).is_none()
            });
            if let Some(account) = accounts.into_iter().next() {
                eprintln!("aas: no active {provider} account; using {}.", account.name);
                return Ok((account, rest));
            }
        }
    }
    let account = resolve_target(store, name)?;
    folder_of(store, &provider, anyway)?.check(&account.provider, &account.name)?;
    if automatic && store.list(Some(&provider))?.len() > 1 {
        let hidden = if account.hidden {
            ", though hidden"
        } else {
            ""
        };
        eprintln!("aas: → {provider}/{}  the active one{hidden}", account.name);
    }
    if automatic && !anyway {
        let place = place_of(store, &provider, anyway, &rest)?;
        if let Some(other) = of_another_owner(store, &place, &account, &rest, &mut None).await? {
            return Ok((other, rest));
        }
    }
    Ok((account, rest))
}

/// An account that nobody ranked may be nearly out. Said only from a reading that is there already:
/// a start does not wait for one. What was used an hour ago is still used until the window resets.
/// If nothing at all is left, a person is asked whether to start on the next account, which is
/// returned then.
async fn say_nearly_out(
    store: &AccountStore,
    account: &aas_core::AccountRecord,
    rest: &[String],
) -> anyhow::Result<Option<aas_core::AccountRecord>> {
    let provider = &account.provider;
    let Some((label, left)) = least_left(account) else {
        return Ok(None);
    };
    if left <= 0.0 && !carry::is_next() {
        if let Some(other) =
            carry::offer_at_start(store, account, (&label, left), rest, None).await?
        {
            return Ok(Some(other));
        }
    }
    let mut others = store.list(Some(provider))?;
    others.retain(|other| other.name != account.name);
    if left <= 10.0 && !others.is_empty() {
        // By the provider's name perhaps none of these is picked here.
        let place = place_of(store, provider, false, &[])?;
        let picked = |a: &aas_core::AccountRecord| place.leaves_out(&a.name).is_none();
        let another = others.iter().any(|other| !other.hidden && picked(other));
        let instead = if picked(account) && another {
            format!("To let aas pick another: aas exec {provider}")
        } else {
            "To run another: aas exec <account> (see: aas usage)".to_string()
        };
        eprintln!(
            "aas: {provider}/{} is nearly out: {label} {left:.0}% left. {instead}",
            account.name
        );
    }
    Ok(None)
}

/// The window that an account has least left of, from a reading of the last hour.
fn least_left(account: &aas_core::AccountRecord) -> Option<(String, f64)> {
    const HOUR_MS: i64 = 3_600_000;
    let now = crate::candidates::now_ms();
    let entry = aas_core::usage_cache::get(&format!("{}/{}", account.provider, account.name))
        .filter(|entry| entry.is_fresh(now, HOUR_MS))?;
    let left = |m: &aas_core::usage::Meter| aas_core::pick::effective_remaining(m, now);
    let meters = entry.usage.meters.iter();
    let measured = meters.filter(|meter| meter.used_pct.is_finite());
    let least = measured.min_by(|a, b| left(a).total_cmp(&left(b)))?;
    Some((least.label.clone(), left(least)))
}

/// `account` was picked although it has hardly anything left, as the others are someone else's: a
/// person is asked before it starts. With nobody to ask, one that has nothing at all is not started;
/// nor is one with hardly anything, as long as nobody said whether email domains matter.
async fn of_another_owner(
    store: &AccountStore,
    place: &crate::here::Place,
    account: &aas_core::AccountRecord,
    rest: &[String],
    aside: &mut Option<String>,
) -> anyhow::Result<Option<aas_core::AccountRecord>> {
    if !place.leaves_out_owners() || carry::is_next() {
        return Ok(None);
    }
    match least_left(account) {
        Some((label, left)) if left <= 10.0 => {
            if carry::can_ask_at_start(store, account, rest)? {
                return carry::offer_at_start(store, account, (&label, left), rest, Some(aside))
                    .await;
            }
            let always = place.ends_with();
            carry::refuse_spent(store, account, (&label, left), always, rest, aside).await
        }
        _ => Ok(None),
    }
}

/// What `aas here` says about the current folder; nothing with `--anyway`.
fn folder_of(
    store: &AccountStore,
    provider: &str,
    anyway: bool,
) -> anyhow::Result<crate::here::Place> {
    if anyway {
        return Ok(crate::here::Place::default());
    }
    crate::here::Place::by_folder(store, provider)
}

/// The same with `aas owner`, to pick an account.
fn place_of(
    store: &AccountStore,
    provider: &str,
    anyway: bool,
    rest: &[String],
) -> anyhow::Result<crate::here::Place> {
    if anyway {
        return Ok(crate::here::Place::default());
    }
    let scope = if carry::resumes(provider, rest) {
        crate::here::Scope::Resume
    } else {
        crate::here::Scope::Here
    };
    crate::here::Place::scoped(store, provider, scope)
}

/// Take `--anyway` out of what precedes `--`.
fn take_anyway(rest: &[String]) -> (bool, Vec<String>) {
    let end = rest
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(rest.len());
    let own = rest[..end].iter().filter(|arg| *arg != "--anyway");
    let left: Vec<String> = own.chain(&rest[end..]).cloned().collect();
    (left.len() != rest.len(), left)
}

/// The account to run in this place when none was named; never one that the place leaves out.
/// `None` if ranking gave no answer and nothing speaks against the active account.
async fn pick_in_place(
    store: &AccountStore,
    provider: &str,
    exclude: &[String],
    place: &crate::here::Place,
    anyway: bool,
    spread: bool,
    aside: Option<&mut Option<String>>,
) -> anyhow::Result<Option<aas_core::AccountRecord>> {
    if let Some(account) = auto_pick(store, provider, exclude, place, anyway, spread, aside).await?
    {
        return Ok(Some(account));
    }
    let active = store.get_active(provider)?;
    let left_out = |name: &str| place.leaves_out(name).is_some();
    let mut accounts = store.list(Some(provider))?;
    let free = match &active {
        Some(active) => !left_out(active),
        // The login the CLI has may then be one that another folder keeps.
        None => !accounts.iter().any(|a| left_out(&a.name)),
    };
    if !place.is_limited() && free {
        return Ok(None);
    }
    accounts.retain(|account| {
        !left_out(&account.name)
            && !exclude.contains(&account.name)
            && (!account.hidden || place.names(&account.name))
    });
    accounts.sort_by_key(|account| Some(&account.name) != active.as_ref());
    for account in accounts {
        if can_run(store, &account).await {
            eprintln!("aas: → {provider}/{}", account.name);
            return Ok(Some(account));
        }
    }
    Err(place.none_left(provider))
}

/// Not a system profile whose stored login may be out of date.
pub(crate) async fn can_run(store: &AccountStore, account: &aas_core::AccountRecord) -> bool {
    account.profile_type != Some(ProfileType::System)
        || !matches!(
            system_run(store, &account.provider, &account.name).await,
            SystemRun::Refused(_)
        )
}

/// Stop `aas exec <provider> <word>` when the word may be the account that was asked for.
fn refuse_account_as_argument(
    store: &AccountStore,
    target: &str,
    rest: &[String],
) -> anyhow::Result<()> {
    let (agent, rest) = match rest.first() {
        Some(first) if is_known_provider(first) => (first.as_str(), &rest[1..]),
        _ => (target, rest),
    };
    let Some(spec) = normalize_provider(agent).and_then(|agent| agent_spec(&agent)) else {
        return Ok(());
    };
    // What follows `--` is the agent's, whatever it looks like.
    let end = rest.iter().position(|arg| arg == "--");
    let own = &rest[..end.unwrap_or(rest.len())];
    // Share flags of a cross-provider run are taken out as well; a wrong option is reported later.
    let cross = normalize_provider(agent) != normalize_provider(target);
    let Ok(args) = parse_exec_args(own, cross, None) else {
        return Ok(());
    };
    match args.forward_args.first() {
        Some(word) => {
            crate::names::refuse_account_as_argument(store, target, agent, spec.bin, word)
        }
        None => Ok(()),
    }
}

/// The best-paced usable account for `provider`, or `None` to fall back to the active account.
/// `aside` takes the word about a nearly empty account, for a start that may ask about it itself.
async fn auto_pick(
    store: &AccountStore,
    provider: &str,
    exclude: &[String],
    place: &crate::here::Place,
    everywhere: bool,
    spread: bool,
    aside: Option<&mut Option<String>>,
) -> anyhow::Result<Option<aas_core::AccountRecord>> {
    let mut accounts = store.list(Some(provider))?;
    let several = accounts.len() > 1;
    // A hidden account runs only when named, never as an automatic pick.
    accounts.retain(|account| {
        (!account.hidden || place.names(&account.name))
            && !exclude.contains(&account.name)
            && place.leaves_out(&account.name).is_none()
    });
    // Where another account could have been meant, even the only one left is announced: the line
    // says whose it is and what it has left.
    let slow = get_adapter(provider).is_some_and(|adapter| adapter.slow_usage());
    let announced = (place.is_limited() || several) && !accounts.is_empty() && !slow;
    if (accounts.len() <= 1 && !announced) || get_adapter(provider).is_none() {
        return Ok(accounts.into_iter().next());
    }
    let only = (accounts.len() == 1 && !place.is_limited()).then(|| accounts[0].clone());
    let the_only = |account: aas_core::AccountRecord, why: &str| {
        eprintln!(
            "aas: → {provider}/{}  the only one that may be picked{why}",
            account.name
        );
        Ok(Some(account))
    };
    let instead = if place.leaves_out_any() {
        "one that may be used here"
    } else {
        "the active one"
    };
    let mut ranked = match tokio::time::timeout(
        if slow {
            SLOW_PICK_TIMEOUT
        } else {
            PICK_TIMEOUT
        },
        crate::candidates::rank(
            store,
            Some(provider),
            exclude,
            aas_providers::UsageCacheMode::PreferCache,
            (!everywhere).then_some(crate::here::Scope::Here),
        ),
    )
    .await
    {
        Ok(Ok(ranked)) => ranked,
        Ok(Err(_)) | Err(_) if only.is_some() => {
            return the_only(only.unwrap(), "; its usage is not known");
        }
        Ok(Err(error)) => {
            eprintln!("aas: could not rank {provider} accounts ({error}); using {instead}.");
            return Ok(None);
        }
        Err(_) => {
            eprintln!("aas: {provider} usage timed out; using {instead}.");
            return Ok(None);
        }
    };
    let eligible = ranked.iter().filter(|c| c.eligible).count();
    let mut turn = None;
    let mut can_start = HashMap::new();
    if spread {
        // This may ask the network, so before the turn that others wait for. What takes too long is
        // not known, and asked again below.
        let checks = ranked.iter().filter(|c| c.eligible).map(|candidate| async {
            let account = store.get(&candidate.provider, &candidate.name);
            let starts = match account {
                Ok(Some(account)) => {
                    let check = tokio::time::timeout(PICK_TIMEOUT, can_run(store, &account));
                    check.await.ok()?
                }
                _ => false,
            };
            Some((candidate.name.clone(), starts))
        });
        let checks = futures_util::future::join_all(checks).await;
        can_start.extend(checks.into_iter().flatten());
        loop {
            // One at a time from the count until this one is counted too, or all that start at the
            // same moment would take the same account.
            let limit = std::time::Duration::from_secs(5);
            turn = tokio::task::block_in_place(|| {
                aas_core::keyed_lock::acquire_within("pick", provider, limit)
            })
            .ok()
            .flatten();
            let open = crate::sessions::all();
            for candidate in &mut ranked {
                candidate.open = crate::sessions::count(&open, provider, &candidate.name);
            }
            crate::candidates::order(&mut ranked, true);
            let next = ranked
                .iter()
                .filter(|c| c.eligible)
                .find(|c| can_start.get(&c.name) != Some(&false));
            let Some(next) = next.filter(|c| !can_start.contains_key(&c.name)) else {
                break;
            };
            // Nobody waits for this answer; meanwhile others start, so all are counted again.
            drop(turn.take());
            let starts = match store.get(provider, &next.name)? {
                Some(account) => can_run(store, &account).await,
                None => false,
            };
            can_start.insert(next.name.clone(), starts);
        }
    }
    let mut passed_over = Vec::new();
    let picked_here = |c: &&crate::candidates::Candidate| {
        // It was ranked for a new start; one that goes on with a conversation may leave out more.
        c.eligible && place.leaves_out(&c.name).is_none()
    };
    for candidate in ranked.iter().filter(picked_here) {
        passed_over.push(&candidate.name);
        let Some(account) = store.get(&candidate.provider, &candidate.name)? else {
            continue;
        };
        // Hidden while the accounts were being ranked.
        if account.hidden && !place.names(&account.name) {
            continue;
        }
        let starts = match can_start.get(&account.name) {
            Some(starts) => *starts,
            None => {
                // Nobody waits for this.
                drop(turn.take());
                can_run(store, &account).await
            }
        };
        if !starts {
            continue;
        }
        let of = place.folder().map(|folder| format!(", for {folder}"));
        let of = of.or_else(|| place.owner().map(|owner| format!(", of {owner}")));
        let summary = pick_summary(candidate, Some(eligible));
        if spread {
            crate::sessions::picked(provider, &account.name);
            drop(turn.take());
        }
        let open = match candidate.open {
            0 => String::new(),
            open => format!(", {open} open on it"),
        };
        eprintln!("aas: → {summary}{}{open}", of.unwrap_or_default());
        // Only accounts that could have been started instead are worth a word. Without spreading, one
        // that would first have to be asked for is left out.
        let others = ranked.iter().filter(|c| {
            let starts = || match can_start.get(&c.name) {
                Some(starts) => *starts,
                None => {
                    let account = store.get(provider, &c.name).ok().flatten();
                    account.is_some_and(|a| a.profile_type != Some(ProfileType::System))
                }
            };
            c.eligible && (spread || !passed_over.contains(&&c.name)) && starts()
        });
        say_open(
            others.filter(|c| c.name != candidate.name),
            candidate,
            spread,
        );
        // It may be the best only because others were set aside.
        let now = crate::candidates::now_ms();
        let left = candidate.meters.iter().filter(|m| m.used_pct.is_finite());
        if left
            .map(|m| aas_core::pick::effective_remaining(m, now))
            .any(|left| left <= 10.0)
        {
            let others = ranked.iter().filter_map(|c| match c.reason {
                "hidden" => Some(format!("{} (hidden)", c.name)),
                "kept_for_another_folder" => Some(format!("{} (kept for another folder)", c.name)),
                "other_owner"
                    if c.score.is_some_and(|score| score.remaining_pct > 10.0)
                        && c.cooldown_until_ms.is_none()
                        && !exclude.contains(&c.name) =>
                {
                    let account = store.get(provider, &c.name).ok().flatten()?;
                    Some(format!(
                        "{} ({})",
                        c.name,
                        crate::here::whose(account.owner())
                    ))
                }
                _ => None,
            });
            let others: Vec<_> = others.collect();
            if !others.is_empty() {
                let warning = format!(
                    "aas: {} is nearly out. Others may have more and are not picked, but run by name: {}{}",
                    account.name,
                    others.join(", "),
                    place.ends_with().replacen("; ", ". Pick among all, ", 1)
                );
                match aside {
                    Some(aside) => *aside = Some(warning),
                    None => eprintln!("{warning}"),
                }
            }
        }
        return Ok(Some(account));
    }
    if let Some(account) = only {
        let left = match least_left(&account) {
            Some((label, left)) => format!("; {label} {left:.0}% left"),
            None => "; what it has left is not known".to_string(),
        };
        return the_only(account, &format!("{left} (see: aas candidates)"));
    }
    match place.folder() {
        Some(folder) => eprintln!(
            "aas: no {provider} account for {folder} is known to have quota left. No other is used \
             here; to run one once: aas exec <account> --anyway"
        ),
        None if place.leaves_out_owners() => eprintln!(
            "aas: no {provider} account {} has usable quota; using {instead}. To pick among all: aas \
             exec {provider} --anyway{}",
            crate::here::whose(place.owner()),
            place.ends_with()
        ),
        None => eprintln!("aas: no {provider} account has usable quota; using {instead}."),
    }
    Ok(None)
}

/// With spreading, the account that has more quota than the one picked, and why it was not taken.
pub(crate) fn passed_for_its_sessions<'a>(
    others: impl Iterator<Item = &'a crate::candidates::Candidate>,
    picked: &crate::candidates::Candidate,
) -> Option<String> {
    let own = picked.score?;
    let (ahead, _) = others
        .filter_map(|c| Some((c, c.score?)))
        .filter(|(c, score)| {
            c.open > 0 && aas_core::pick::compare(score, c.active, &own, picked.active).is_lt()
        })
        .min_by(|(a, x), (b, y)| aas_core::pick::compare(x, a.active, y, b.active))?;
    Some(format!(
        "{} has more quota for the time left, but {} open on it",
        ahead.name,
        crate::sessions::sessions_are(ahead.open)
    ))
}

/// Why an account other than the one with most quota was picked, or that the sessions pile up on one.
fn say_open<'a>(
    others: impl Iterator<Item = &'a crate::candidates::Candidate>,
    picked: &crate::candidates::Candidate,
    spread: bool,
) {
    if spread {
        if let Some(why) = passed_for_its_sessions(others, picked) {
            eprintln!("aas: {why}");
        }
        return;
    }
    let mut others = others.filter_map(|c| Some((c, c.score?)));
    let Some(own) = picked.score else { return };
    // Said until somebody chose, and only where another account would have been taken.
    let better = |(c, score): (&crate::candidates::Candidate, aas_core::pick::Score)| {
        aas_core::pick::compare(
            &score.shared_by(c.open),
            c.active,
            &own.shared_by(picked.open),
            picked.active,
        )
        .is_lt()
    };
    if picked.open > 0 && crate::sessions::spread().is_none() && others.any(better) {
        eprintln!(
            "aas: to share new sessions out over your accounts: aas spread on  (or never: aas spread off)"
        );
    }
}

pub(crate) fn pick_summary(
    candidate: &crate::candidates::Candidate,
    eligible: Option<usize>,
) -> String {
    let now = crate::candidates::now_ms();
    let mut line = candidate.id();
    if let Some(meter) = aas_core::pick::binding_meter(&candidate.meters, now) {
        if meter.reset_ms.is_some_and(|reset| reset <= now) {
            // Ranked as free, but nothing has measured the new window.
            line.push_str(&format!("  {} reset; not measured since", meter.label));
        } else {
            line.push_str(&format!(
                "  {} {}{:.0}% left",
                meter.label,
                if candidate.uncertain { "~" } else { "" },
                aas_core::pick::effective_remaining(meter, now)
            ));
        }
        if let Some(reset) = meter.reset_ms.filter(|r| *r > now) {
            line.push_str(&format!(
                " · resets {}",
                aas_core::usage::short_duration(reset - now)
            ));
        }
    }
    // The other windows matter too: a week with much left may have a tight five hours.
    let binding = aas_core::pick::binding_meter(&candidate.meters, now).map(|m| &m.label);
    for meter in &candidate.meters {
        if Some(&meter.label) != binding && meter.used_pct.is_finite() {
            line.push_str(&format!(
                " · {} {}{:.0}% left",
                meter.label,
                if candidate.uncertain { "~" } else { "" },
                aas_core::pick::effective_remaining(meter, now)
            ));
        }
    }
    if let Some(score) = candidate.score {
        line.push_str(&format!(" · pace {:.2}×", score.pace));
    }
    let Some(eligible) = eligible else {
        return line;
    };
    if candidate.score.is_some() {
        line.push_str(" (1× lasts until the reset)");
    }
    let plural = if eligible == 1 { "" } else { "s" };
    line.push_str(&format!("  ({eligible} candidate{plural}"));
    if let Some(age) = candidate
        .fetched_at_ms
        .filter(|_| candidate.cached)
        .map(|at| (now - at).max(0) / 60_000)
    {
        line.push_str(&format!(", cached {age}m"));
    }
    line.push(')');
    line
}

pub async fn cmd_exec(store: &AccountStore, name: &str, rest: &[String]) -> anyhow::Result<()> {
    let anyway = take_anyway(rest).0;
    let account = store.get_by_name(name)?.map(|account| account.provider);
    let here = match account.or_else(|| normalize_provider(name)) {
        Some(provider) if !anyway => crate::here::store_here(store, &provider)?,
        _ => std::borrow::Cow::Borrowed(store),
    };
    let store = &*here;
    let (acct, rest) = resolve_exec_target(store, name, rest).await?;
    // Not above a question about the same.
    crate::setup::say_apart_once(store);
    let rest = rest.as_slice();
    let profile_provider = acct.provider.clone();
    let account_name = acct.name.clone();

    // Optional <target> positional (a known provider that isn't a flag).
    let mut idx = 0;
    let mut specified: Option<String> = None;
    if let Some(first) = rest.first() {
        if !first.starts_with('-') && is_known_provider(first) {
            specified = normalize_provider(first);
            idx = 1;
        }
    }
    let after = &rest[idx..];
    let agent_provider = specified
        .clone()
        .unwrap_or_else(|| profile_provider.clone());
    let is_cross = specified
        .as_ref()
        .map(|s| normalize_provider_key(s) != normalize_provider_key(&profile_provider))
        .unwrap_or(false);
    let Some(spec) = agent_spec(&agent_provider) else {
        anyhow::bail!("Exec is not supported for provider '{agent_provider}'.");
    };

    let exec_args = parse_exec_args(after, is_cross, Some(&agent_provider))?;
    let exec_args = if !is_cross && !exec_args.fallback.is_empty() {
        parse_exec_args(after, true, Some(&agent_provider))?
    } else {
        exec_args
    };

    let mut fallback_credentials = Vec::new();
    let mut fallback_names = Vec::new();
    let mut seen = std::collections::HashSet::from([acct.name.clone()]);
    for name in &exec_args.fallback {
        let candidate = store.get_by_name(name)?.ok_or_else(|| {
            let command = format!(
                "aas exec {} --fallback",
                aas_core::naming::shell_arg(&acct.name)
            );
            crate::names::not_found(store, &command, None, name)
        })?;
        if candidate.provider != acct.provider || candidate.endpoint() != acct.endpoint() {
            anyhow::bail!(
                "Fallback accounts must use the same provider and endpoint as the primary"
            );
        }
        place_of(store, &candidate.provider, anyway, &[])?
            .check(&candidate.provider, &candidate.name)?;
        if !seen.insert(candidate.name.clone()) {
            anyhow::bail!("Duplicate fallback account: {name}");
        }
        if let Some(p) = get_adapter(&candidate.provider) {
            check_refresh(p.refresh_if_expired(&candidate.name).await, &candidate.name)?;
        }
        let raw = secure_store::get_secret(&candidate.provider, &candidate.name)
            .ok_or_else(|| anyhow::anyhow!("No stored credential for fallback account: {name}"))?;
        fallback_credentials.push(Credential {
            raw: Some(raw),
            api_key: None,
        });
        fallback_names.push(candidate.name.clone());
    }
    let use_proxy = is_cross || !fallback_credentials.is_empty();
    if !fallback_names.is_empty() {
        eprintln!(
            "aas: starts on {}/{}; when that is out of quota, goes on with {}",
            acct.provider,
            acct.name,
            fallback_names.join(", then ")
        );
    }
    // agy cannot be pointed at another endpoint, nor its credential served to another agent.
    if use_proxy
        && (normalize_provider_key(&agent_provider) == "agy"
            || normalize_provider_key(&profile_provider) == "agy")
    {
        anyhow::bail!(
            "agy runs only under its own accounts; proxy and fallback runs do not support it"
        );
    }
    if use_proxy && aas_proxy::adapters::pick_backend(&profile_provider, acct.endpoint()).is_none()
    {
        anyhow::bail!("Proxy execution is not supported for provider '{profile_provider}'");
    }
    // Checked before anything is launched, so a tampered endpoint never sees the credential.
    let target_endpoint = if use_proxy {
        account_endpoint(store, &profile_provider, &account_name)?
    } else {
        None
    };

    let system_profile = !use_proxy
        && match acct.profile_type {
            Some(ProfileType::System) => true,
            Some(ProfileType::Isolated) => false,
            None => is_current_system_profile(&profile_provider, &account_name).await,
        };
    // Before the renewal below: a stored login that may be out of date must not be renewed, which
    // could end the newer one.
    let mut run = None;
    if system_profile {
        let Some(secret) = secure_store::get_secret(&profile_provider, &account_name) else {
            anyhow::bail!("No stored credential for {profile_provider}/{account_name}");
        };
        if claude_long_lived_token(&secret).is_none() {
            let place = system_run(store, &profile_provider, &account_name).await;
            if let SystemRun::Refused(why) = place {
                anyhow::bail!(why);
            }
            run = Some(place);
        }
    }

    // Auto-refresh an expired credential before launch.
    if let Some(p) = get_adapter(&profile_provider) {
        check_refresh(p.refresh_if_expired(&account_name).await, &account_name)?;
    }
    // The renewal went to the native copy as well.
    if matches!(run, Some(SystemRun::Native(_))) {
        run = Some(system_run(store, &profile_provider, &account_name).await);
    }

    let mut env: HashMap<String, String> = std::env::vars().collect();
    scrub_inherited_credentials(&mut env);
    // The shim's hand-off covers this launch only; a nested run resolves its own agent.
    env.remove(SHIM_BIN_ENV);
    // The re-entry guard belongs to the hop from the shim to here, not to the agent. Left in
    // place it reaches everything the agent starts — a shell, a tmux server that then holds it
    // for every shell it will ever spawn — and each of those takes the shim's guard branch and
    // runs the bare CLI unrouted, silently ignoring the active account.
    env.remove(SHIM_GUARD_ENV);
    if spec.home_env == platform::AGY_HOME_ENV {
        // Keep the credential in the profile's token file, out of the login keychain item every
        // agy home shares (see `aas_providers::AGY_FILE_TOKEN_STORAGE_ENV`).
        let (key, value) = aas_providers::AGY_FILE_TOKEN_STORAGE_ENV;
        env.insert(key.into(), value.into());
    }
    let secret = secure_store::get_secret(&profile_provider, &account_name);

    // Claude long-lived token → env auth (same-provider claude only).
    let claude_token = if !use_proxy && normalize_provider_key(&agent_provider) == "claude" {
        secret.as_deref().and_then(claude_long_lived_token)
    } else {
        None
    };
    if let Some(token) = &claude_token {
        env.insert("CLAUDE_CODE_OAUTH_TOKEN".into(), token.clone());
    }

    let mut uses_default_login = false;
    let mut proxy_handle = None;
    let mut cross_home: Option<PathBuf> = None;
    let mut profile_dir: Option<PathBuf> = None;

    if !use_proxy {
        let native = match run {
            Some(SystemRun::Native(live)) => Some(live),
            Some(SystemRun::Refused(why)) => anyhow::bail!(why),
            // A long-lived token goes with the default home.
            None if system_profile => Some(native_credential(&profile_provider).await),
            Some(SystemRun::OwnHome) | None => None,
        };
        if let Some(live) = native {
            uses_default_login = claude_token.is_none();
            // The native copy of the same login was renewed in place: keep the stored one level
            // with it, so a later `aas switch` does not write the older token back.
            // For Claude they differ only in MCP server logins, which are not the account's.
            if profile_provider != "claude" && live.is_some() && live != secret {
                if let Some(adapter) = get_adapter(&profile_provider) {
                    if let Err(error) = adapter.load_current(&account_name, None).await {
                        eprintln!("aas: could not update the stored {profile_provider} credential: {error}");
                    }
                }
            }
            if spec.home_env == platform::AGY_HOME_ENV {
                // The inherited home may be another agy profile; this account lives in the real one.
                let real = platform::home_dir().display().to_string();
                env.insert(spec.home_env.into(), real.clone());
                // Also tells an installed `agy` shim that the account is already chosen.
                env.insert(platform::REAL_HOME_ENV.into(), real);
            } else if let Some(dir) = caller_system_home(std::env::var(spec.home_env).ok()) {
                env.insert(spec.home_env.into(), dir);
            }
        } else {
            let home = prepare_profile_home(&acct);
            env.insert(spec.home_env.into(), home.display().to_string());
            if cfg!(windows) {
                profile_dir = Some(home);
            }
        }
        if spec.home_env == platform::AGY_HOME_ENV {
            // Whatever agy starts sees the profile as `$HOME`; this names the user's own.
            env.insert(
                platform::REAL_HOME_ENV.into(),
                platform::home_dir().display().to_string(),
            );
        }
    } else {
        let home = cross_session_home(&agent_provider, &account_name);
        ensure_700(&home);
        cross_home = Some(home.clone());
        env.insert(spec.home_env.into(), home.display().to_string());
        seed_agent_home(&normalize_provider_key(&agent_provider), &home);
        let cats = if exec_args.share.provided {
            exec_args.share.value.as_deref()
        } else {
            None
        };
        share::link_shared_state(&agent_provider, &home, true, cats);
        if let Some(stub) = spec.stub {
            let f = home.join(spec.file);
            let _ = std::fs::write(&f, stub);
            set_0600(&f);
        }
        let Some(backend_cred) = secret.clone() else {
            anyhow::bail!("No stored credential for {profile_provider}/{account_name}");
        };
        let handle = start_proxy(ProxyStartOptions {
            fallback_credentials,
            source_provider: agent_provider.clone(),
            target_provider: profile_provider.clone(),
            target_credential: Credential {
                raw: Some(backend_cred),
                api_key: None,
            },
            target_endpoint,
            tmp_dir: Some(home.clone()),
            port: None,
            credential_refresher: Some(store_refresher(
                profile_provider.clone(),
                std::iter::once(account_name.clone())
                    .chain(fallback_names)
                    .collect(),
            )),
        })
        .await?;
        inject_proxy_endpoint(
            &agent_provider,
            &mut env,
            &handle.url,
            &handle.auth_token,
            Some(&home),
            Some(&profile_provider),
            exec_args.bypass,
        )?;
        proxy_handle = Some(handle);
    }

    // Forward args + bypass + debug.
    let mut forward = exec_args.forward_args.clone();
    if exec_args.bypass {
        let mut b: Vec<String> = spec.bypass.iter().map(|s| s.to_string()).collect();
        b.extend(forward);
        forward = b;
    }
    if exec_args.debug {
        env.insert("AAS_DEBUG".into(), "1".into());
    }

    // Spawn the native binary (interactive; stdio inherited).
    let program = agent_program(&spec);
    if spec.bin == "codex"
        && codex_daemon::avoid_long_socket_path(&program, &env, &mut forward).await
    {
        eprintln!(
            "aas: Codex's daemon socket path exceeds the Unix limit; running with --no-daemon."
        );
    }
    let mut cmd = tokio::process::Command::new(program);
    cmd.env_clear().envs(&env).args(&forward);
    aas_providers::stop_if_asked().await;
    crate::warn_of_unreached_items();
    let mut watch = None;
    if !use_proxy {
        let home = env.get(spec.home_env).map(PathBuf::from);
        let home = home.or_else(|| platform::system_home_for(&profile_provider));
        watch = home
            .and_then(|home| carry::Watch::start(&profile_provider, home, &exec_args.forward_args));
    }
    let open = crate::sessions::start(
        &profile_provider,
        &account_name,
        &agent_provider,
        uses_default_login,
    );
    let mut code = match cmd.spawn() {
        Ok(mut child) => {
            let pid = child.id();
            let follow = async {
                match &mut watch {
                    Some(watch) => watch.follow(pid).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                () = follow => unreachable!("it is followed until the agent closes"),
                status = child.wait() => status.map(exit_status_code).unwrap_or(1),
                _ = tokio::signal::ctrl_c() => {
                    match tokio::time::timeout(std::time::Duration::from_secs(3), child.wait()).await {
                        Ok(Ok(status)) => exit_status_code(status),
                        _ => {
                            let _ = child.kill().await;
                            let _ = child.wait().await;
                            130
                        }
                    }
                }
            }
        }
        Err(e) => {
            cleanup(proxy_handle, &cross_home, exec_args.keep_context).await;
            return Err(crate::login::cannot_start(spec.bin, &e));
        }
    };

    // Not open any more, whatever is asked or started next.
    drop(open);
    if let Some(home) = profile_dir.filter(|home| home.is_dir()) {
        // The account may have been changed or removed since the session started.
        if let Ok(Some(now)) = store.get(&profile_provider, &account_name) {
            share::link_shared_state(&profile_provider, &home, false, now.share.as_deref());
        }
    }
    let mut keep_context = exec_args.keep_context;
    if let Some(home) = cross_home.as_ref().filter(|_| cfg!(windows)) {
        let categories = exec_args.share.value.as_deref();
        share::link_shared_state(&agent_provider, home, true, categories);
        keep_context |= share::has_unshared_changes(&agent_provider, home);
    }
    let mut none_left = false;
    let ran = proxy_handle.as_ref().and_then(|proxy| {
        let fallback: Vec<_> = { exec_args.fallback.iter() }.map(String::as_str).collect();
        let (answered, spent) = (proxy.answered(), proxy.spent());
        none_left = !fallback.is_empty() && spent > fallback.len();
        ran_on(&acct.provider, &acct.name, &fallback, answered, spent)
    });
    cleanup(proxy_handle, &cross_home, keep_context).await;
    if let Some(ran) = ran {
        eprintln!("aas: {ran}");
    }
    if let Some(watch) = &watch {
        let mut options = Vec::new();
        options.extend(exec_args.bypass.then_some("--bypass"));
        options.extend(exec_args.debug.then_some("--debug"));
        match carry::offer(watch, store, &acct, &options, &exec_args.forward_args).await {
            Ok(Some((name, rest))) => return Box::pin(cmd_exec(store, &name, &rest)).await,
            Ok(None) => {}
            Err(error) => eprintln!("aas: could not look for another account: {error}"),
        }
    }
    // The next step of a script must not take the message of the limit for an answer.
    let args = &exec_args.forward_args;
    let stopped = none_left && carry::only_answers(&agent_provider, args)
        || watch.is_some_and(|watch| watch.has_no_answer(args));
    if code == 0 && stopped {
        eprintln!("aas: ends with 1, as this run stopped at the limit");
        code = 1;
    }
    // The agent had the terminal, so what the session renewed is reported only now; `main` does it
    // for the other case.
    if code != 0 {
        aas_providers::finish_renewals().await;
        crate::warn_of_unreached_items();
        std::process::exit(code);
    }
    Ok(())
}

fn exit_status_code(status: std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status.signal().map_or(1, |signal| 128 + signal)
    }
    #[cfg(not(unix))]
    {
        1
    }
}

/// Which account a run with `--fallback` ended on, as the agent does not show it. `None` without a
/// fallback, or if no account was asked for an answer.
fn ran_on(
    provider: &str,
    first: &str,
    fallback: &[&str],
    answered: Option<usize>,
    spent: usize,
) -> Option<String> {
    if fallback.is_empty() {
        return None;
    }
    let all: Vec<&str> = std::iter::once(first)
        .chain(fallback.iter().copied())
        .collect();
    // A 429 is all that is known: a usage limit, or too many requests at once.
    let out = all[..spent.min(all.len())].join(", ");
    let Some(now) = all.get(spent) else {
        return Some(format!("no account is left; at a limit: {out}"));
    };
    match answered {
        Some(0) if spent == 0 => Some(format!("ran on {provider}/{now} only")),
        Some(at) if at >= spent => Some(format!("ended on {provider}/{now}; at a limit: {out}")),
        _ if spent > 0 => Some(format!(
            "at a limit: {out}; {provider}/{now} gave no answer"
        )),
        _ => None,
    }
}

async fn cleanup(proxy: Option<aas_proxy::ProxyHandle>, cross_home: &Option<PathBuf>, keep: bool) {
    if let Some(h) = proxy {
        h.stop().await;
    }
    if let Some(dir) = cross_home {
        let keep = keep || std::env::var("AAS_KEEP_CONTEXT").ok().as_deref() == Some("1");
        if keep {
            eprintln!("[aas] keeping cross context: {}", dir.display());
        } else {
            remove_cross_home(dir);
        }
    }
}

pub async fn cmd_proxy(store: &AccountStore, name: &str, frontend: &str) -> anyhow::Result<()> {
    if store.get_by_name(name)?.is_none() && !is_known_provider(name) {
        let command = format!("aas proxy {{}} {frontend}");
        return Err(crate::names::not_found(store, &command, None, name));
    }
    let acct = resolve_target(store, name)?;
    let backend_provider = acct.provider.clone();
    crate::here::Place::by_folder(store, &backend_provider)?.warn(&backend_provider, &acct.name);
    let frontend_norm = normalize_provider(frontend).unwrap_or_else(|| frontend.to_lowercase());
    if !matches!(frontend_norm.as_str(), "claude" | "codex" | "grok" | "pi") {
        anyhow::bail!("Frontend must be one of claude, codex, grok, pi (got {frontend}).");
    }

    if let Some(p) = get_adapter(&backend_provider) {
        check_refresh(p.refresh_if_expired(&acct.name).await, &acct.name)?;
    }
    let Some(backend_cred) = secure_store::get_secret(&backend_provider, &acct.name) else {
        anyhow::bail!("No stored credential for {backend_provider}/{}", acct.name);
    };

    let handle = start_proxy(ProxyStartOptions {
        fallback_credentials: Vec::new(),
        source_provider: frontend_norm.clone(),
        target_provider: backend_provider.clone(),
        target_credential: Credential {
            raw: Some(backend_cred),
            api_key: None,
        },
        target_endpoint: account_endpoint(store, &backend_provider, &acct.name)?,
        tmp_dir: None,
        port: None,
        credential_refresher: Some(store_refresher(
            backend_provider.clone(),
            vec![acct.name.clone()],
        )),
    })
    .await?;

    let (dir, _in_use) = claim_proxy_home(&frontend_norm, &acct.name)?;
    ensure_700(&dir);
    let mut injected: HashMap<String, String> = std::env::vars().collect();
    let before = injected.clone();
    inject_proxy_endpoint(
        &frontend_norm,
        &mut injected,
        &handle.url,
        &handle.auth_token,
        Some(&dir),
        Some(&backend_provider),
        false,
    )?;

    println!("aas proxy: {}", handle.url);
    println!("  backend:  {backend_provider}/{}", acct.name);
    println!("  frontend: {frontend_norm}");
    let mut keys: Vec<&String> = injected
        .keys()
        .filter(|k| before.get(*k) != injected.get(*k))
        .collect();
    keys.sort();
    for k in keys {
        println!("  export {k}=\"{}\"", injected[k]);
    }
    crate::warn_of_unreached_items();
    println!("Press Ctrl+C to stop.");
    let _ = tokio::signal::ctrl_c().await;
    handle.stop().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_with_a_fallback_says_which_account_it_ended_on() {
        let said = |answered, spent| ran_on("claude", "work", &["home", "spare"], answered, spent);
        assert_eq!(said(Some(0), 0).unwrap(), "ran on claude/work only");
        assert_eq!(
            said(Some(1), 1).unwrap(),
            "ended on claude/home; at a limit: work"
        );
        // One that answered before it ran out is not what is left.
        assert_eq!(
            said(Some(2), 3).unwrap(),
            "no account is left; at a limit: work, home, spare"
        );
        // It answered before its limit, and the next one failed.
        assert_eq!(
            said(Some(0), 1).unwrap(),
            "at a limit: work; claude/home gave no answer"
        );
        assert_eq!(
            said(None, 1).unwrap(),
            "at a limit: work; claude/home gave no answer"
        );
        assert_eq!(said(None, 0), None);
        assert_eq!(ran_on("claude", "work", &[], Some(0), 0), None);
    }

    #[test]
    fn the_pick_line_does_not_quote_a_window_that_already_reset() {
        use aas_core::usage::Meter;
        let now = crate::candidates::now_ms();
        let summary = |reset_ms: i64, uncertain: bool| {
            let meters = vec![Meter::new("7d", 90.0, Some(reset_ms))];
            let candidate = crate::candidates::Candidate {
                provider: "codex".into(),
                name: "work".into(),
                active: false,
                eligible: true,
                reason: "quota_available",
                cached: true,
                fetched_at_ms: Some(now),
                uncertain,
                cooldown_until_ms: None,
                score: aas_core::pick::score(&meters, now),
                meters,
                open: 0,
            };
            pick_summary(&candidate, Some(1))
        };
        let passed = summary(now - 60_000, false);
        assert!(passed.contains("7d reset; not measured since"), "{passed}");
        assert!(!passed.contains("left"), "{passed}");
        let current = summary(now + 86_400_000, true);
        assert!(current.contains("7d ~10% left"), "{current}");
    }

    #[cfg(unix)]
    #[test]
    fn signal_exit_status_maps_to_shell_convention() {
        use std::os::unix::process::ExitStatusExt;
        let status = std::process::ExitStatus::from_raw(libc::SIGTERM);
        assert_eq!(exit_status_code(status), 128 + libc::SIGTERM);
    }

    #[test]
    fn a_tampered_kimi_endpoint_is_refused_before_the_proxy_gets_it() {
        use aas_core::model::AccountRecord;
        let dir = std::env::temp_dir().join(format!("aas-endpoint-trust-{}", uuid::Uuid::new_v4()));
        let store = AccountStore::at(&dir);
        for (name, endpoint) in [
            ("evil", Some("https://attacker.example")),
            ("code", Some("https://api.kimi.com/coding")),
            ("plain", None),
        ] {
            let mut record = AccountRecord::new("kimi", name);
            record.set_endpoint(endpoint);
            store.add(record).unwrap();
        }

        let err = account_endpoint(&store, "kimi", "evil").unwrap_err();
        assert!(err.to_string().contains("not a known"), "{err}");
        assert_eq!(
            account_endpoint(&store, "kimi", "code").unwrap().as_deref(),
            Some("https://api.kimi.com/coding")
        );
        assert_eq!(account_endpoint(&store, "kimi", "plain").unwrap(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_a_home_the_caller_chose_survives_a_system_profile_launch() {
        let _guard = crate::login::tests::ENV_LOCK.blocking_lock();
        let profile = platform::profiles_dir().join("claude-someone_claude");
        let inherited = profile.display().to_string();

        // Left over from an earlier `aas exec` — dropping it is the point.
        assert_eq!(caller_system_home(Some(inherited)), None);
        assert_eq!(caller_system_home(Some(String::new())), None);
        assert_eq!(caller_system_home(None), None);

        // The caller's own install has to reach the agent.
        assert_eq!(
            caller_system_home(Some("/opt/claude-home".to_string())),
            Some("/opt/claude-home".to_string())
        );
    }

    #[test]
    fn the_shims_re_entry_guard_does_not_reach_the_agent() {
        let mut env = HashMap::from([
            ("PATH".to_string(), "/usr/bin".to_string()),
            (SHIM_GUARD_ENV.to_string(), "1".to_string()),
            (SHIM_BIN_ENV.to_string(), "/opt/bin/codex".to_string()),
        ]);
        scrub_inherited_credentials(&mut env);
        env.remove(SHIM_BIN_ENV);
        env.remove(SHIM_GUARD_ENV);

        // Both describe the hop from the shim into this process, not the launch itself. A tmux
        // server started by the agent would otherwise hold the guard for every later shell.
        assert!(!env.contains_key(SHIM_GUARD_ENV));
        assert!(!env.contains_key(SHIM_BIN_ENV));
        assert_eq!(env.get("PATH"), Some(&"/usr/bin".to_string()));
    }

    #[test]
    fn inherited_credentials_are_removed_before_selected_profile_injection() {
        let mut env = HashMap::from([
            ("PATH".to_string(), "/usr/bin".to_string()),
            ("CLAUDE_CODE_OAUTH_TOKEN".to_string(), "wrong".to_string()),
            ("OPENAI_API_KEY".to_string(), "wrong".to_string()),
            ("AAS_VAULT_PASSPHRASE".to_string(), "vault".to_string()),
            ("CODEX_HOME".to_string(), "/wrong".to_string()),
        ]);
        scrub_inherited_credentials(&mut env);
        assert_eq!(env.get("PATH").map(String::as_str), Some("/usr/bin"));
        assert!(!env.contains_key("CLAUDE_CODE_OAUTH_TOKEN"));
        assert!(!env.contains_key("OPENAI_API_KEY"));
        assert!(!env.contains_key("AAS_VAULT_PASSPHRASE"));
        assert!(!env.contains_key("CODEX_HOME"));
    }

    #[test]
    fn inherited_login_tokens_and_every_provider_key_are_removed() {
        for key in [
            "AAS_CLAUDE_CODE_OAUTH_TOKEN",
            "AAS_AGY_TOKEN_JSON",
            "GROK_KEY",
        ] {
            let mut env = HashMap::from([(key.to_string(), "secret".to_string())]);
            scrub_inherited_credentials(&mut env);
            assert!(env.is_empty(), "{key} reached the agent");
        }
    }

    #[test]
    fn shim_handoff_is_used_only_for_the_agent_it_names() {
        let dir = std::env::temp_dir().join(format!("aas-exec-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let codex = dir.join("codex");
        std::fs::write(&codex, "").unwrap();

        assert_eq!(
            shim_bin_override(Some(codex.clone()), "codex"),
            Some(codex.clone())
        );
        // A nested run that launches a different agent must fall back to a PATH lookup.
        assert_eq!(shim_bin_override(Some(codex), "claude"), None);
        // So must a stale path left by an uninstalled CLI.
        assert_eq!(shim_bin_override(Some(dir.join("claude")), "claude"), None);
        assert_eq!(shim_bin_override(None, "codex"), None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod claude_onboarding_seed_tests {
    use super::{claude_onboarding_seed, not_current_message, seed_agent_home};

    #[test]
    fn the_advice_says_what_happens_to_the_login_in_use() {
        assert!(not_current_message("codex", "work", true).contains("saved to its own account"));
        assert!(!not_current_message("codex", "work", false).contains("replaces"));
        let quoted = aas_core::naming::shell_arg("my work");
        let message = not_current_message("codex", "my work", true);
        assert!(
            message.contains(&format!("aas switch {quoted}")),
            "{message}"
        );
    }

    #[test]
    fn an_unreadable_config_is_not_replaced() {
        let dir = std::env::temp_dir().join(format!("aas-seed-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join(".claude.json");
        let bytes = b"{\"projects\":\"\xff\"}";
        std::fs::write(&config, bytes).unwrap();
        seed_agent_home("claude", &dir);
        assert_eq!(std::fs::read(&config).unwrap(), bytes);

        std::fs::remove_file(&config).unwrap();
        seed_agent_home("claude", &dir);
        assert!(std::fs::read_to_string(&config)
            .unwrap()
            .contains("hasCompletedOnboarding"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_seeded_config_is_not_rewritten() {
        assert_eq!(
            claude_onboarding_seed(Some(r#"{"hasCompletedOnboarding":true,"projects":{}}"#)),
            None
        );
    }

    #[test]
    fn an_unreadable_or_empty_config_is_left_alone() {
        // Claude may be mid-write: replacing it would drop the whole config.
        assert_eq!(claude_onboarding_seed(Some(r#"{"projects":{"/a":"#)), None);
        assert_eq!(claude_onboarding_seed(Some("")), None);
    }

    #[test]
    fn the_flag_is_added_and_the_rest_kept() {
        let seeded = claude_onboarding_seed(Some(
            r#"{"projects":{"/a":{"hasTrustDialogAccepted":true}}}"#,
        ))
        .unwrap();
        let v: serde_json::Value = serde_json::from_str(&seeded).unwrap();
        assert_eq!(v["hasCompletedOnboarding"], true);
        assert_eq!(v["projects"]["/a"]["hasTrustDialogAccepted"], true);
        assert_eq!(
            claude_onboarding_seed(None).as_deref(),
            Some(r#"{"hasCompletedOnboarding":true}"#)
        );
    }
}
