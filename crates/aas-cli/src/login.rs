//! Login flow. Mirrors asx `runLoginFlow` (cli.ts:348-502): long-lived Claude token, Z.AI API
//! key, and native OAuth login into an isolated (or system) profile home.

use crate::ui;
use aas_core::naming::{derive_account_name, normalize_provider_key, profile_home};
use aas_core::platform;
use aas_core::secure_store;
use aas_core::store::AccountStore;
use aas_providers::{Provider, Relation};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// Starts the name of the temporary profile a login signs in to:
/// `.login-stage-<account>-<pid>-<uuid>`.
const STAGE_PREFIX: &str = ".login-stage-";

/// No sign-in takes this long. The process id alone does not settle it: with a state directory
/// shared between hosts or containers, the login may be running on another one.
const STAGE_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// The provider, stage name and process id in a temporary profile's directory name. A removal that
/// was itself cut short leaves `.deleted-<directory name>.<pid>.<seq>`, which counts too.
fn parse_stage_dir(dir_name: &str) -> Option<(&str, &str, u32)> {
    let live_name = match dir_name.strip_prefix(".deleted-") {
        Some(deleted) => deleted.rsplitn(3, '.').nth(2)?,
        None => dir_name,
    };
    let at = live_name.find(&format!("-{STAGE_PREFIX}"))?;
    let (provider, stage) = (&live_name[..at], &live_name[at + 1..]);
    let mut parts = stage.rsplitn(3, '-');
    let id = parts.next()?;
    let pid = parts.next()?.parse().ok()?;
    let known = aas_providers::get_adapter(provider).is_some();
    (known && id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        .then_some((provider, stage, pid))
}

/// Remove the temporary profiles of logins that were interrupted, with the credential one may
/// hold. Best effort: the next login tries again.
fn remove_abandoned_stages() {
    let Ok(entries) = std::fs::read_dir(platform::profiles_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let dir_name = entry.file_name().to_string_lossy().into_owned();
        let Some((provider, stage, pid)) = parse_stage_dir(&dir_name) else {
            continue;
        };
        let old = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > STAGE_MAX_AGE));
        if old && process_is_gone(pid) {
            // The stage name is already in its on-disk form, which maps to itself.
            // The directory is the only record of the stage's Keychain item: keep it until that is gone.
            if secure_store::delete_secret(provider, stage).is_ok() {
                let _ = secure_store::cleanup_quarantines(provider, stage);
            }
        }
    }
}

#[cfg(unix)]
fn process_is_gone(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // Signal 0 only asks whether the process exists. Zero would mean our own process group.
    pid > 0
        && unsafe { libc::kill(pid, 0) } != 0
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// Unknown here, so nothing is removed.
#[cfg(not(unix))]
fn process_is_gone(_pid: u32) -> bool {
    false
}

/// Native login argv, with the provider's headless/device flag appended when requested.
fn build_login_command(provider: Provider, device_auth: bool) -> anyhow::Result<Vec<String>> {
    let mut cmd = provider.login_command().ok_or_else(|| {
        anyhow::anyhow!(
            "Login flow is not supported for provider '{}'.",
            provider.id()
        )
    })?;
    if device_auth && provider == Provider::Codex {
        cmd.push("--device-auth".to_string());
    }
    Ok(cmd)
}

fn home_env_var(provider_key: &str) -> Option<&'static str> {
    match provider_key {
        "claude" => Some("CLAUDE_CONFIG_DIR"),
        "codex" => Some("CODEX_HOME"),
        "grok" => Some("GROK_HOME"),
        "pi" => Some("PI_CODING_AGENT_DIR"),
        "agy" => Some(platform::AGY_HOME_ENV),
        _ => None,
    }
}

#[cfg(unix)]
fn ensure_700(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}
#[cfg(not(unix))]
fn ensure_700(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)
}

/// asx `seedAgentHome` (claude only): merge `{hasCompletedOnboarding:true}` into `.claude.json`.
fn seed_agent_home(provider_key: &str, dir: &Path) -> anyhow::Result<()> {
    if provider_key != "claude" {
        return Ok(());
    }
    let p = dir.join(".claude.json");
    let current = std::fs::read_to_string(&p).ok();
    if let Some(seeded) = crate::exec::claude_onboarding_seed(current.as_deref()) {
        secure_store::write_restricted_file(&p, &seeded)?;
    }
    Ok(())
}

fn prompt_secret(msg: &str) -> anyhow::Result<String> {
    Ok(rpassword::prompt_password(msg)?.trim().to_string())
}

/// Run the provider's own CLI against `home`, or against its system install when `home` is `None`.
///
/// Neither the shim nor an enclosing `aas exec` session may redirect it: both would point it at
/// another account's profile, and the sign-in would replace that account's credential.
fn run_native(
    cmd: &[String],
    home_var: Option<&str>,
    home: Option<&Path>,
) -> anyhow::Result<std::process::ExitStatus> {
    let mut c = Command::new(platform::native_agent_program(&cmd[0]));
    c.args(&cmd[1..]);
    // A shim found on PATH runs the real CLI instead of re-entering `aas exec <active>`.
    c.env(crate::exec::SHIM_GUARD_ENV, "1");
    match (home_var, home) {
        (Some(var), Some(dir)) => {
            c.env(var, dir);
        }
        // A home the user chose themselves is their system install and stays.
        (Some(var), None) if platform::inherits_managed_home(var) => {
            c.env_remove(var);
        }
        _ => {}
    }
    // stdio inherited by default → interactive login works.
    c.status().map_err(|error| cannot_start(&cmd[0], &error))
}

/// Why the agent CLI `bin` did not start. The system's own text for a missing program names
/// neither the program nor what to do about it.
pub(crate) fn cannot_start(bin: &str, error: &std::io::Error) -> anyhow::Error {
    if error.kind() == std::io::ErrorKind::NotFound {
        anyhow::anyhow!(
            "`{bin}` was not found on PATH. aas runs the agent's own CLI: install it, then try again."
        )
    } else {
        anyhow::anyhow!("could not start {bin}: {error}")
    }
}

/// Whether `raw` is an agy token document that can sign in.
fn is_agy_token(raw: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(raw)
        .ok()
        .and_then(|v| {
            v.pointer("/token/refresh_token")
                .and_then(|t| t.as_str())
                .map(|t| !t.is_empty())
        })
        .unwrap_or(false)
}

/// Sign agy in with `home` as its home directory.
///
/// agy has no login subcommand: started bare, it signs in first and then opens its interactive
/// session. The sign-in is complete once a new token lands in the profile, so agy is stopped
/// there instead of leaving the user inside a session they did not ask for.
///
/// [`aas_providers::AGY_LOGIN_FILE_STORAGE_ENV`] makes agy keep the token in its file (where aas
/// reads it back) and sign in through a URL and a pasted code, which works without a local
/// browser — a headless login needs nothing more.
async fn run_agy_login(home: &Path) -> anyhow::Result<()> {
    let token = home.join(aas_core::naming::AGY_TOKEN_FILE);
    let before = std::fs::read_to_string(&token).ok();
    let signed_in = || {
        std::fs::read_to_string(&token)
            .ok()
            .filter(|raw| Some(raw) != before.as_ref() && is_agy_token(raw))
            .is_some()
    };
    let (marker, value) = aas_providers::AGY_LOGIN_FILE_STORAGE_ENV;
    let mut child = tokio::process::Command::new(platform::native_agent_program("agy"))
        .env(platform::AGY_HOME_ENV, home)
        .env(platform::REAL_HOME_ENV, platform::home_dir())
        .env(marker, value)
        .env(
            aas_providers::AGY_FILE_TOKEN_STORAGE_ENV.0,
            aas_providers::AGY_FILE_TOKEN_STORAGE_ENV.1,
        )
        .env_remove("GEMINI_API_KEY")
        .env_remove("AGY_ADC_AUTH")
        .current_dir(home)
        .spawn()
        .map_err(|error| cannot_start("agy", &error))?;
    loop {
        tokio::select! {
            status = child.wait() => {
                let status = status?;
                if signed_in() {
                    return Ok(());
                }
                anyhow::bail!(match status.code() {
                    Some(code) => format!("agy exited with code {code} before the sign-in finished"),
                    None => "agy was terminated before the sign-in finished".to_string(),
                });
            }
            _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {
                if signed_in() {
                    stop_agy(&mut child).await;
                    return Ok(());
                }
            }
        }
    }
}

/// End agy politely so it restores the terminal, then forcibly if it does not.
async fn stop_agy(child: &mut tokio::process::Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        // SAFETY: signalling a child this process spawned and has not yet reaped.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
        if tokio::time::timeout(std::time::Duration::from_secs(3), child.wait())
            .await
            .is_ok()
        {
            return;
        }
    }
    let _ = child.kill().await;
    let _ = child.wait().await;
}

/// Refuse to store a sign-in that belongs to someone other than the account it is meant for. The
/// browser signs in whoever is logged in there, and storing that would silently replace the only
/// copy of the account's own credential.
///
/// `signed_in` yields the live sign-in's email, asked for only when there is one to compare it
/// with, and `command` is the aas command that would store it. Without both emails the sign-in is
/// accepted.
pub(crate) async fn reject_other_identity(
    provider: Provider,
    target: &str,
    signed_in: impl std::future::Future<Output = Option<String>>,
    command: &str,
) -> anyhow::Result<()> {
    let recorded = AccountStore::open_default()
        .get(provider.id(), target)?
        .and_then(|account| account.email);
    let Some(recorded) = recorded else {
        return Ok(());
    };
    match signed_in.await {
        Some(email) if !email.eq_ignore_ascii_case(&recorded) => {
            // It comes from the credential, so it must not reach the terminal raw.
            let email = email.replace(char::is_control, "?");
            anyhow::bail!(
            "signed in as {email}, but {target} belongs to {recorded}; {target} was left as it was. \
             Sign in as {recorded}, or store this one under its own name: aas {command} {} <new-name>. \
             To hand {target} over to {email}, run `aas email {} {email}` first.",
            provider.id(),
            aas_core::naming::shell_arg(target)
        )
        }
        _ => Ok(()),
    }
}

/// Refuse to load a credential nobody can put a name to over an account known to be someone's.
/// Claude's owner is looked up over the network, which a long-lived token cannot do, and a Grok key
/// in the environment has none. `live` is the credential the load would store.
/// The other providers either name the owner in the credential or never can.
pub(crate) fn reject_unknown_identity(
    provider: Provider,
    target: &str,
    email: Option<&str>,
    live: Option<&str>,
) -> anyhow::Result<()> {
    if email.is_some() || !matches!(provider, Provider::Claude | Provider::Grok) {
        return Ok(());
    }
    let recorded = AccountStore::open_default()
        .get(provider.id(), target)?
        .and_then(|account| account.email);
    let (Some(recorded), Some(live)) = (recorded, live) else {
        return Ok(());
    };
    let stored = aas_core::secure_store::get_secret(provider.id(), target);
    if stored.is_none_or(|stored| provider.same_credential(&stored, live)) {
        return Ok(());
    }
    let long_lived = provider == Provider::Claude && provider.has_key(target);
    anyhow::bail!(
        "could not tell whose {0} credential this is, and {target} belongs to {recorded}; {target} \
         was left as it was. Store this one under its own name: aas load {0} <new-name>. To renew \
         {target} instead, run: aas login {0} {1}{2}",
        provider.id(),
        aas_core::naming::shell_arg(target),
        if long_lived { " --long-lived" } else { "" }
    )
}

/// Whether the credential `live` is certainly not of the person and place, such as a workspace, whose
/// login `name` has.
pub(crate) async fn is_of_another(
    store: &AccountStore,
    provider: Provider,
    name: &str,
    email: Option<&str>,
    live: &str,
) -> anyhow::Result<bool> {
    let relation = provider.relation(name, live).await;
    is_other(store, provider, name, email, relation)
}

fn is_other(
    store: &AccountStore,
    provider: Provider,
    name: &str,
    email: Option<&str>,
    relation: Relation,
) -> anyhow::Result<bool> {
    Ok(match relation {
        Relation::Same | Relation::Unknown | Relation::NotTold => false,
        Relation::OtherWorkspace => true,
        // Unless the account was handed over with `aas email`.
        Relation::OtherPerson => {
            let recorded = store.get(provider.id(), name)?.and_then(|a| a.email);
            !matches!((&recorded, email), (Some(a), Some(b)) if a.eq_ignore_ascii_case(b))
        }
    })
}

/// Store the sign-in that was just made in the current home, unless it is not `target`'s. One address
/// can be in several workspaces, and the browser signs in to the one used last. `replace` stores it
/// even then, as long as the email is the same.
async fn store_sign_in(provider: Provider, target: &str, replace: bool) -> anyhow::Result<()> {
    let email = provider.current_email().await;
    let signed_in = async { email.clone() };
    reject_other_identity(provider, target, signed_in, "login").await?;
    let live = provider.loadable_credential().await;
    anyhow::ensure!(
        !live
            .as_deref()
            .is_some_and(|live| provider.is_signed_out(live)),
        "{} is still signed out after this, so nothing was stored",
        provider.id()
    );
    if replace && email.is_none() {
        let account = AccountStore::open_default().get(provider.id(), target)?;
        if let Some(recorded) = account.and_then(|account| account.email) {
            ui::warn(format!(
                "could not tell whose this sign-in is; {target} is still listed as {recorded}"
            ));
        }
    }
    if let Some(live) = live.filter(|_| !replace) {
        let store = AccountStore::open_default();
        let place = match provider {
            Provider::Claude => "organization",
            Provider::Grok => "team",
            _ => "workspace",
        };
        let relation = provider.relation_of_sign_in(target, &live).await;
        let ways_out = format!(
            "store this one under its own name: aas login {0} <new-name>. To put it in the place of \
             the login {target} has: aas login {0} {1} --replace",
            provider.id(),
            aas_core::naming::shell_arg(target)
        );
        if relation == Relation::NotTold {
            anyhow::bail!(
                "could not tell which {place} this sign-in is of, so {target} was left as it was. \
                 Try again later, or {ways_out}"
            );
        }
        if is_other(&store, provider, target, email.as_deref(), relation)? {
            anyhow::ensure!(
                !provider.has_several_logins(target),
                "{target} holds several sign-ins, and this one would replace them all, so it was \
                 left as it was. You can {ways_out}"
            );
            anyhow::bail!(
                "as far as aas can tell, this sign-in is of another {place} or person than {target}, \
                 which was left as it was. Sign in again and choose the {place} of {target}, or \
                 {ways_out}"
            );
        }
    }
    provider.load_current(target, None).await?;
    // The browser may have been signed in to another account than the name says. The stored email
    // does not tell, as it stays when a sign-in reports none.
    if let Some(email) = email {
        ui::step(format!("This sign-in is of {email}"));
    }
    Ok(())
}

async fn login_in_home(
    provider: Provider,
    target: &str,
    home: &Path,
    device_auth: bool,
    replace: bool,
) -> anyhow::Result<Option<String>> {
    let key = normalize_provider_key(provider.id());
    let env_var = home_env_var(&key);
    let cmd = build_login_command(provider, device_auth)?;
    // A shell may still carry another credential: `aas exec` hands a long-lived Claude account to
    // its session through a variable, and `aas export` does the same with a Grok key. Left set, it
    // outranks the login that is about to happen and would be stored under `target` instead.
    for name in provider.credential_env() {
        std::env::remove_var(name);
    }

    let env = env_var.map(|ev| (ev, home));
    ui::step(format!(
        "Signing in to {} as \"{target}\"{}",
        provider.id(),
        if device_auth { " (headless)" } else { "" }
    ));
    // The browser may be signed in as someone else, which is refused only when that is done.
    let recorded = AccountStore::open_default()
        .get(provider.id(), target)?
        .and_then(|account| account.email);
    if let Some(email) = recorded.filter(|_| !replace) {
        ui::hint(format!(
            "{target} is {email}: sign in as that. For another login, stop here and give a new name"
        ));
    }
    if provider == Provider::Agy {
        ui::hint("open the URL agy prints, sign in, then paste the code it shows back here");
        run_agy_login(home).await?;
    } else {
        if device_auth {
            ui::hint("follow the device-code prompt below");
        } else {
            ui::hint("a browser will open — finish the sign-in there");
        }
        let status = run_native(&cmd, env_var, Some(home))?;
        if !status.success() {
            let message = match status.code() {
                Some(code) => format!("native login exited with code {code}"),
                None => "native login was terminated by a signal".to_string(),
            };
            anyhow::bail!(message);
        }
    }

    // Load the newly logged-in session out of the profile home, not the system install.
    // An override, rather than the environment variable itself: an inherited value naming a
    // profile home is discounted when a provider home is resolved, and this one is deliberate.
    if let Some((ev, home)) = env {
        platform::set_home_override(ev, home);
    }
    let res = store_sign_in(provider, target, replace).await;
    if let Some((ev, _)) = env {
        platform::clear_home_override(ev);
    }
    res?;
    Ok(Some(target.to_string()))
}

/// After a new sign-in to an account made by `aas load`: the CLI gets it as well if it was using
/// this account. The sign-in is stored already, so nothing here makes it fail.
async fn finish_loaded_account(
    provider: Provider,
    target: &str,
    before: aas_providers::LoginsBefore,
    is_active: bool,
) {
    let update = before.native_was_its_own() || is_active;
    match provider.finish_sign_in(target, before, update).await {
        Ok(Some(owner)) => ui::success(format!(
            "Saved the login that was in use to {}/{owner}, which held an older copy",
            provider.id()
        )),
        Ok(None) => {}
        Err(error) => ui::warn(format!(
            "the new login is stored in aas, but outside aas {} keeps the one it had: {error}",
            provider.id()
        )),
    }
    if !update {
        ui::hint(format!(
            "the current {0} login may be another account's and was left as it was. To use \
             {target} there:  aas switch {0} {1}",
            provider.id(),
            aas_core::naming::shell_arg(target)
        ));
    }
}

/// Returns the final account name on success, or `None` if the flow was aborted.
pub async fn run_login_flow(
    provider: Provider,
    name: Option<&str>,
    long_lived: bool,
    device_auth: bool,
    system_home: bool,
    endpoint: Option<&str>,
    replace: bool,
) -> anyhow::Result<Option<String>> {
    let key = normalize_provider_key(provider.id());
    let target = name
        .map(String::from)
        .unwrap_or_else(|| derive_account_name(None, provider.id()));
    let store = AccountStore::open_default();
    store.validate_account_identity(provider.id(), &target)?;
    // Without a name every login lands on the same default one, so a second account would
    // replace the first.
    if name.is_none() && store.get(provider.id(), &target)?.is_some() {
        anyhow::bail!(
            "{target} already exists. To add another account: aas login {0} <new-name>. \
             To sign in to it again: aas login {0} {1}",
            provider.id(),
            aas_core::naming::shell_arg(&target)
        );
    }

    // Nor is a second one stored under a name that nobody chose.
    if name.is_none() && !store.list(Some(provider.id()))?.is_empty() {
        anyhow::bail!(
            "Name the account, as other {0} accounts are stored already. Nothing was signed in to.\n  \
             Another one:     aas login {0} <new-name>\n  \
             One that is stored, again:  aas login {0} <name>   (see: aas list {0})",
            provider.id()
        );
    }

    if !replace && !(long_lived && provider == Provider::Claude) && provider.has_key(&target) {
        let (kind, renew) = match provider {
            Provider::Claude => ("a long-lived token", " --long-lived"),
            _ => ("an API key or another credential without a sign-in", ""),
        };
        let name = aas_core::naming::shell_arg(&target);
        let renew = if renew.is_empty() {
            String::new()
        } else {
            format!(" To renew it: aas login {} {name}{renew}.", provider.id())
        };
        anyhow::bail!(
            "{target} has {kind}, which signing in would replace. It was left as it was.{renew} To \
             add the login as another account: aas login {0} <new-name>. To replace it: aas login {0} \
             {name} --replace",
            provider.id()
        );
    }

    if device_auth && provider == Provider::Claude && !long_lived {
        ui::hint("claude has no device flow — use `--long-lived` for headless setups.");
    }

    // 1. Claude long-lived token (claude setup-token).
    if long_lived && provider == Provider::Claude {
        let cmd = vec!["claude".to_string(), "setup-token".to_string()];
        ui::step(format!(
            "Setting up a long-lived token for claude as \"{target}\""
        ));
        let status = run_native(&cmd, home_env_var(&key), None)?;
        if !status.success() {
            let message = match status.code() {
                Some(code) => format!("setup-token exited with code {code}"),
                None => "setup-token was terminated by a signal".to_string(),
            };
            anyhow::bail!(message);
        }
        let token = match std::env::var("AAS_CLAUDE_CODE_OAUTH_TOKEN") {
            Ok(t) if !t.trim().is_empty() => t.trim().to_string(),
            _ => prompt_secret("Paste the long-lived token (CLAUDE_CODE_OAUTH_TOKEN): ")?,
        };
        if token.is_empty() {
            anyhow::bail!("No token provided.");
        }
        provider.load_long_lived_token(&target, &token).await?;
        return Ok(Some(target));
    }

    // 2. API-key providers (Z.AI, Kimi). The provider table decides which these are, so a new
    // third-party provider needs no branch here.
    if provider.takes_api_key_login() {
        let upper = key.to_uppercase();
        let key_val = match std::env::var(format!("AAS_{upper}_API_KEY"))
            .or_else(|_| std::env::var(format!("{upper}_API_KEY")))
        {
            Ok(k) if !k.trim().is_empty() => k.trim().to_string(),
            _ => prompt_secret(&format!("Paste {} API key: ", provider.id()))?,
        };
        if key_val.is_empty() {
            anyhow::bail!("No API key provided.");
        }
        // Keys are scoped to the platform that issued them, so the host is chosen at login and
        // recorded on the account rather than guessed at call time.
        let endpoints = provider.endpoints();
        if !endpoints.is_empty() && endpoint.is_none() {
            ui::hint(format!(
                "no --endpoint given; validating against the default ({})",
                endpoints[0].label
            ));
            ui::hint(format!(
                "other {} hosts: {}",
                provider.id(),
                endpoints[1..]
                    .iter()
                    .map(|entry| format!("{} ({})", entry.id, entry.label))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        provider
            .validate_and_store_key(&target, &key_val, endpoint)
            .await?;
        return Ok(Some(target));
    }

    // 3. Pi authenticates interactively inside its TUI (`/login`) and has no standalone login
    // subcommand. A complete auth.json can still be supplied for a headless/import flow.
    if provider == Provider::Pi {
        if let Ok(raw) = std::env::var("PI_AUTH_JSON") {
            if !raw.trim().is_empty() {
                provider.load_pi_auth_json(&target, raw.trim()).await?;
                return Ok(Some(target));
            }
        }
        anyhow::bail!(
            "Pi has no non-interactive login command. Run `pi`, complete `/login`, then `aas load pi {}`. Or set PI_AUTH_JSON to a complete auth.json document.",
            aas_core::naming::shell_arg(&target)
        );
    }

    // agy signs in through its own TUI (below). A token document issued on another machine can
    // be supplied instead, for a host where agy cannot run interactively.
    if provider == Provider::Agy {
        if let Ok(raw) = std::env::var("AAS_AGY_TOKEN_JSON") {
            if !raw.trim().is_empty() {
                provider.load_agy_token_json(&target, raw.trim()).await?;
                return Ok(Some(target));
            }
        }
    }

    // 4. Providers without a native login flow.
    if provider.login_command().is_none() {
        anyhow::bail!(
            "Login flow is not supported for provider '{}'.",
            provider.id()
        );
    }

    // 5. An account made by `aas load` shares the native home, which may hold another account's
    // login by now, possibly its only copy. So it signs in to a fresh home like any other, and the
    // native login follows only if it was this account's.
    let before = system_home.then(|| provider.logins_before_sign_in(&target));
    let is_active = store.get_active(provider.id())?.as_deref() == Some(target.as_str());

    // 6. Authenticate in a fresh sibling home. The existing profile is
    // never touched until provider.load_current has validated the new credential and atomically
    // committed it under `target`.
    remove_abandoned_stages();
    let stage_name = format!(
        "{STAGE_PREFIX}{}-{}-{}",
        target,
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    );
    let dir: PathBuf = profile_home(provider.id(), &stage_name);
    ensure_700(&dir)?;
    seed_agent_home(&key, &dir)?;
    let login_result = login_in_home(provider, &target, &dir, device_auth, replace).await;
    let cleanup_result = secure_store::delete_secret(provider.id(), &stage_name);
    if let (Some(before), Ok(Some(_))) = (before, &login_result) {
        finish_loaded_account(provider, &target, before, is_active).await;
    }
    match (login_result, cleanup_result) {
        (Ok(account), Ok(())) => Ok(account),
        (Ok(account), Err(cleanup)) => {
            ui::warn(format!(
                "login succeeded, but staging profile cleanup was deferred: {cleanup}"
            ));
            Ok(account)
        }
        (Err(error), Ok(())) => Err(error),
        (Err(error), Err(cleanup)) => {
            Err(error.context(format!("staging profile cleanup also failed: {cleanup}")))
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Held by every test that sets or depends on `AAS_CONFIG_DIR`.
    pub(crate) static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[test]
    fn codex_device_login_adds_headless_flag() {
        let command = build_login_command(Provider::Codex, true).unwrap();
        assert_eq!(command, ["codex", "login", "--device-auth"]);
    }

    #[test]
    fn grok_login_does_not_invent_a_device_flag() {
        let command = build_login_command(Provider::Grok, true).unwrap();
        assert_eq!(command, ["grok", "login"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn only_abandoned_login_stages_are_removed() {
        let _guard = ENV_LOCK.lock().await;
        let root = std::env::temp_dir().join(format!("aas-login-stages-{}", uuid::Uuid::new_v4()));
        std::env::set_var("AAS_CONFIG_DIR", &root);
        let mut child = Command::new("true").spawn().unwrap();
        let gone = child.id();
        child.wait().unwrap();

        let stage = |account: &str, pid: u32| {
            format!(
                "{STAGE_PREFIX}{account}-{pid}-{}",
                uuid::Uuid::new_v4().simple()
            )
        };
        let abandoned = stage("my-work@x", gone);
        let recent = stage("recent", gone);
        let running = stage("other", std::process::id());
        let account = ".login-stage-work";
        for name in [abandoned.as_str(), &recent, &running, account] {
            secure_store::set_secret("codex", name, "token").unwrap();
        }
        let half_deleted = platform::profiles_dir().join(format!(
            ".deleted-{}.{gone}.0",
            aas_core::naming::safe_profile_dir_name("codex", &stage("x", gone))
        ));
        std::fs::create_dir_all(&half_deleted).unwrap();
        let long_ago = std::time::SystemTime::now() - 2 * STAGE_MAX_AGE;
        for dir in [
            profile_home("codex", &abandoned),
            profile_home("codex", &running),
            profile_home("codex", account),
            half_deleted.clone(),
        ] {
            let dir = std::fs::File::open(dir).unwrap();
            dir.set_modified(long_ago).unwrap();
        }
        remove_abandoned_stages();

        assert!(!profile_home("codex", &abandoned).exists());
        assert!(!half_deleted.exists());
        for name in [recent.as_str(), &running, account] {
            assert!(secure_store::get_secret("codex", name).is_some(), "{name}");
        }

        std::env::remove_var("AAS_CONFIG_DIR");
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_isolated_relogin_preserves_existing_profile() {
        use std::os::unix::fs::PermissionsExt;

        let _guard = ENV_LOCK.lock().await;
        let root = std::env::temp_dir().join(format!(
            "aas-login-rollback-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake = bin.join("codex");
        std::fs::write(&fake, "#!/bin/sh\nexit 42\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o700)).unwrap();
        crate::test_program::settle(&fake);

        let previous_path = std::env::var_os("PATH");
        std::env::set_var("PATH", &bin);
        std::env::set_var("AAS_CONFIG_DIR", root.join("config"));
        let store = AccountStore::open_default();
        store
            .add(aas_core::model::AccountRecord::new("codex", "existing"))
            .unwrap();
        secure_store::set_secret("codex", "existing", "old-credential").unwrap();
        let home = profile_home("codex", "existing");
        std::fs::write(home.join("settings.json"), "keep-settings").unwrap();

        let error = run_login_flow(
            Provider::Codex,
            Some("existing"),
            false,
            false,
            false,
            None,
            false,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("exited with code 42"));
        assert_eq!(
            secure_store::get_secret("codex", "existing").as_deref(),
            Some("old-credential")
        );
        assert_eq!(
            std::fs::read_to_string(home.join("settings.json")).unwrap(),
            "keep-settings"
        );

        match previous_path {
            Some(path) => std::env::set_var("PATH", path),
            None => std::env::remove_var("PATH"),
        }
        std::env::remove_var("AAS_CONFIG_DIR");
        let _ = std::fs::remove_dir_all(root);
    }
}
