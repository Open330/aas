//! `aas export <name>` — print the shell env needed to use a profile in the current shell.
//!
//!   eval "$(aas export zai work)"      # POSIX
//!   aas export codex work | source     # (fish)
//!
//! The output also unsets what an earlier export of the same provider may have left behind. Only
//! those shell lines go to stdout, so it is safe to `eval`. Hints go to stderr.

use crate::ui;
use aas_core::model::ProfileType;
use aas_core::naming::{normalize_provider_key, profile_home};
use aas_core::platform;
use aas_core::secure_store;
use aas_core::store::AccountStore;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

#[derive(clap::ValueEnum, Clone, Copy, Debug, Default)]
pub enum Shell {
    #[default]
    Posix,
    Powershell,
    Fish,
}

fn esc_posix(v: &str) -> String {
    v.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('$', "\\$")
        .replace('`', "\\`")
}

/// For fish's single quotes. Inside its double quotes a backtick cannot be escaped: `\`` stays two
/// characters.
fn esc_fish(v: &str) -> String {
    v.replace('\\', "\\\\").replace('\'', "\\'")
}

fn esc_ps(v: &str) -> String {
    v.replace('`', "``").replace('"', "`\"").replace('$', "`$")
}

fn fmt_line(shell: Shell, k: &str, v: &str) -> String {
    match shell {
        Shell::Posix => format!("export {k}=\"{}\"", esc_posix(v)),
        Shell::Fish => format!("set -gx {k} '{}'", esc_fish(v)),
        Shell::Powershell => format!("$env:{k} = \"{}\"", esc_ps(v)),
    }
}

fn fmt_unset(shell: Shell, k: &str) -> String {
    match shell {
        // The closing semicolon keeps an unquoted `eval $(aas export …)`, or fish's
        // `eval (aas export …)`, working: both join the lines.
        Shell::Posix => format!("unset {k};"),
        // Erasing a variable that is not set fails.
        Shell::Fish => format!("set -e {k}; or true;"),
        Shell::Powershell => format!("$env:{k} = $null"),
    }
}

fn claude_long_lived_token(raw: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(raw).ok()?;
    if v.get("type").and_then(|t| t.as_str()) == Some("claude-code-oauth-token") {
        return v.get("token").and_then(|t| t.as_str()).map(String::from);
    }
    None
}

/// Extract the Grok bearer key from the stored auth (JSON `{key}` or `{name:{key}}`, else raw).
fn grok_bearer(raw: &str) -> Option<String> {
    match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(v) => {
            if let Some(k) = v.get("key").and_then(|x| x.as_str()) {
                return Some(k.to_string());
            }
            if let Some(obj) = v.as_object() {
                for (_, val) in obj {
                    if let Some(k) = val.get("key").and_then(|x| x.as_str()) {
                        return Some(k.to_string());
                    }
                }
            }
            None
        }
        Err(_) => Some(raw.to_string()),
    }
}

/// The variables a shell needs in order to *be* `<provider>/<name>`.
///
/// Whatever `aas exec` installs for the same account, since both answer the same question — a
/// credential the agent takes from the environment where one exists, and the profile home, which
/// is where the session itself lives. A system profile uses the provider's default home and so
/// names none.
fn profile_env_vars(
    key: &str,
    system: bool,
    home: String,
    secret: Option<&str>,
) -> Vec<(&'static str, String)> {
    let mut vars: Vec<(&'static str, String)> = Vec::new();
    match key {
        "claude" => {
            // A long-lived token reaches Claude Code only through the environment, and wins over
            // whatever the config dir holds — so it accompanies the home rather than replacing it.
            // Exporting it alone used to leave the agent authenticated as the account while
            // writing its history and settings into `~/.claude`.
            if let Some(tok) = secret.and_then(claude_long_lived_token) {
                vars.push(("CLAUDE_CODE_OAUTH_TOKEN", tok));
            }
            if !system {
                vars.push(("CLAUDE_CONFIG_DIR", home));
            }
        }
        "codex" => {
            if !system {
                vars.push(("CODEX_HOME", home));
            }
        }
        "grok" => {
            if !system {
                vars.push(("GROK_HOME", home));
            }
            if let Some(k) = secret.and_then(grok_bearer) {
                vars.push(("XAI_API_KEY", k));
            }
        }
        "zai" => {
            if let Some(k) = secret {
                vars.push(("ZAI_API_KEY", k.to_string()));
                vars.push(("ZAI_KEY", k.to_string()));
            }
        }
        "kimi" => {
            if let Some(k) = secret {
                // Both names are in circulation: Kimi's own docs use the Moonshot spelling.
                vars.push(("KIMI_API_KEY", k.to_string()));
                vars.push(("MOONSHOT_API_KEY", k.to_string()));
            }
        }
        "pi" if !system => vars.push(("PI_CODING_AGENT_DIR", home)),
        _ => {}
    }
    vars
}

/// The provider's own variables that `vars` leaves unset.
///
/// An account exported earlier in the same shell may have set them, and would win over this one: a
/// long-lived Claude token outranks the profile home, and a system account names no home to
/// replace the previous one. `managed_home` tells whether the shell's current value of a home
/// variable is a profile aas handed out; a home the user chose is left alone.
fn stale_env_vars(
    key: &str,
    vars: &[(&'static str, String)],
    managed_home: impl Fn(&str) -> bool,
) -> Vec<String> {
    // Only names `profile_env_vars` can set: any other key in the shell is the user's own.
    let credentials: &[&str] = match key {
        "claude" => &["CLAUDE_CODE_OAUTH_TOKEN"],
        "grok" => &["XAI_API_KEY"],
        "zai" => &["ZAI_API_KEY", "ZAI_KEY"],
        "kimi" => &["KIMI_API_KEY", "MOONSHOT_API_KEY"],
        _ => &[],
    };
    let mut stale: Vec<String> = credentials.iter().map(|name| name.to_string()).collect();
    if let Some(home) = crate::exec::agent_home_env(key) {
        // agy's is `$HOME` itself, which no shell can do without.
        if home != platform::AGY_HOME_ENV && managed_home(home) {
            stale.push(home.to_string());
        }
    }
    stale.retain(|name| !vars.iter().any(|(set, _)| *set == name.as_str()));
    stale
}

pub async fn cmd_export(store: &AccountStore, name: &str, shell: Shell) -> anyhow::Result<()> {
    let Some(acct) = store.get_by_name(name)? else {
        return Err(crate::names::not_found(store, "aas export", None, name));
    };
    let key = normalize_provider_key(&acct.provider);
    // The agent started from this shell no longer asks aas.
    crate::here::Place::by_folder(store, &acct.provider)?.warn(&acct.provider, &acct.name);
    let mut system = acct.profile_type == Some(ProfileType::System);
    let secret = secure_store::get_secret(&acct.provider, &acct.name);
    let mut refused = None;
    // The default home is of no use while another account is signed in there.
    let has_home = matches!(key.as_str(), "claude" | "codex" | "grok" | "pi" | "agy");
    if system
        && has_home
        && secret
            .as_deref()
            .and_then(claude_long_lived_token)
            .is_none()
    {
        match crate::exec::system_run(store, &acct.provider, &acct.name).await {
            crate::exec::SystemRun::Native(_) => {}
            crate::exec::SystemRun::OwnHome => {
                system = false;
                if key != "agy" {
                    crate::exec::prepare_profile_home(&acct);
                }
            }
            // Going on clears what an earlier export left, which would be another account's.
            crate::exec::SystemRun::Refused(why) => refused = Some(why),
        }
    }
    let home = profile_home(&acct.provider, &acct.name)
        .display()
        .to_string();

    if key == "agy" && !system {
        // agy reads its profile from `$HOME`; exporting that would move the whole shell's home.
        ui::warn(format!(
            "{}/{} runs with its profile as the home directory, which a shell export cannot do safely.",
            acct.provider, acct.name
        ));
        ui::hint(format!(
            "run under it:  aas exec {}",
            aas_core::naming::shell_arg(name)
        ));
        return Ok(());
    }
    let vars = profile_env_vars(&key, system, home, secret.as_deref());

    for k in stale_env_vars(&key, &vars, platform::inherits_managed_home) {
        println!("{}", fmt_unset(shell, &k));
    }

    let refused = refused.map(ui::warn).is_some();
    if vars.is_empty() {
        if refused {
            // Said above.
        } else if system {
            ui::warn(format!(
                "{}/{} is a system profile — it uses the provider's default home; no variables to set.",
                acct.provider, acct.name
            ));
        } else {
            ui::warn(format!(
                "Nothing to export for {}/{}.",
                acct.provider, acct.name
            ));
        }
        return Ok(());
    }

    for (k, v) in &vars {
        println!("{}", fmt_line(shell, k, v));
    }
    // Only nudge when run interactively (not when the output is being eval'd/piped).
    if std::io::stdout().is_terminal() {
        ui::hint(format!(
            "apply with:  eval \"$(aas export {})\"",
            aas_core::naming::shell_arg(name)
        ));
    }
    Ok(())
}

fn vault_passphrase() -> anyhow::Result<String> {
    if let Ok(passphrase) = std::env::var("AAS_VAULT_PASSPHRASE") {
        if passphrase.is_empty() {
            anyhow::bail!("AAS_VAULT_PASSPHRASE cannot be empty");
        }
        return Ok(passphrase);
    }
    let first = rpassword::prompt_password("Vault passphrase: ").map_err(|error| {
        anyhow::anyhow!(
            "could not ask for the vault passphrase ({error}). Without a terminal, give it in \
             AAS_VAULT_PASSPHRASE"
        )
    })?;
    if first.is_empty() {
        anyhow::bail!("vault passphrase cannot be empty");
    }
    let second = rpassword::prompt_password("Confirm passphrase: ")?;
    if first != second {
        anyhow::bail!("vault passphrases do not match");
    }
    Ok(first)
}

/// Export every account + credential as a portable bundle (for host-to-host migration).
fn export_all(out: Option<&Path>, vault: bool) -> anyhow::Result<()> {
    #[cfg(windows)]
    if out.is_some() && !vault {
        anyhow::bail!(
            "refusing plaintext credential-file export on Windows because owner-only ACLs cannot be guaranteed; use --vault or pipe stdout directly"
        );
    }
    if out.is_none() && std::io::stdout().is_terminal() {
        anyhow::bail!(
            "refusing to print {} to the terminal; use -o <file> or pipe it: aas export --all | ssh other-host aas import -",
            if vault { "an encrypted vault" } else { "every account's credentials" }
        );
    }
    let bundle = aas_import::export_bundle()?;
    let n = bundle.accounts.len();
    let bytes = if vault {
        aas_import::encrypt_bundle(&bundle, &vault_passphrase()?)?
    } else {
        format!("{}\n", serde_json::to_string_pretty(&bundle)?).into_bytes()
    };
    match out {
        Some(path) => {
            secure_store::write_private_new(path, &bytes).map_err(|error| {
                if error.kind() == std::io::ErrorKind::AlreadyExists {
                    return anyhow::anyhow!(
                        "{} exists already, and aas does not write over it. Give another name with -o, or move \
                         that file away first.",
                        path.display()
                    );
                }
                anyhow::anyhow!(
                    "could not create export destination {}: {error}",
                    path.display()
                )
            })?;
            ui::success(format!(
                "Exported {n} accounts (with credentials{}) → {}",
                if vault { ", encrypted" } else { "" },
                path.display()
            ));
            if !vault {
                ui::warn(
                    "this file holds plaintext credentials — transfer securely, then delete it.",
                );
            }
        }
        None => std::io::stdout().write_all(&bytes)?,
    }
    Ok(())
}

/// Dispatch for the `export` command: `--all` → bundle, otherwise per-account shell env.
pub async fn run(
    store: &AccountStore,
    name: Option<String>,
    account: Option<String>,
    all: bool,
    vault: bool,
    shell: Shell,
    out: Option<PathBuf>,
) -> anyhow::Result<()> {
    if all {
        if name.is_some() || account.is_some() {
            anyhow::bail!("--all cannot be combined with an account name");
        }
        return export_all(out.as_deref(), vault);
    }
    if vault {
        anyhow::bail!("--vault requires --all");
    }
    if out.is_some() {
        anyhow::bail!("--out requires --all");
    }
    let resolved = match (name, account) {
        (Some(provider), Some(account)) => {
            let key = normalize_provider_key(&provider);
            if store.get(&key, &account)?.is_none() {
                return Err(crate::names::not_found(
                    store,
                    "aas export",
                    Some(&provider),
                    &account,
                ));
            }
            Some(account)
        }
        (Some(name), None) => Some(name),
        (None, Some(_)) => unreachable!("clap cannot populate the second positional alone"),
        (None, None) => None,
    };
    match resolved {
        Some(n) => cmd_export(store, &n, shell).await,
        None => {
            ui::error("specify an account, or --all to export every account");
            ui::hint("e.g.  aas export codex work   |   aas export --all");
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LONG_LIVED: &str = r#"{"type":"claude-code-oauth-token","token":"sk-ant-oat01-test"}"#;
    const OAUTH: &str = r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat02-test"}}"#;

    fn names(vars: &[(&'static str, String)]) -> Vec<&'static str> {
        vars.iter().map(|(k, _)| *k).collect()
    }

    #[test]
    fn a_long_lived_claude_token_ships_with_the_profile_home() {
        let vars = profile_env_vars("claude", false, "/p/claude-a".into(), Some(LONG_LIVED));
        assert_eq!(
            names(&vars),
            ["CLAUDE_CODE_OAUTH_TOKEN", "CLAUDE_CONFIG_DIR"],
            "the token says who you are; the home says where the session lives"
        );
        assert_eq!(vars[0].1, "sk-ant-oat01-test");
        assert_eq!(vars[1].1, "/p/claude-a");
    }

    #[test]
    fn a_claude_system_profile_keeps_the_providers_default_home() {
        assert_eq!(
            names(&profile_env_vars(
                "claude",
                true,
                "/p/claude-a".into(),
                Some(LONG_LIVED)
            )),
            ["CLAUDE_CODE_OAUTH_TOKEN"]
        );
        assert!(profile_env_vars("claude", true, "/p/claude-a".into(), Some(OAUTH)).is_empty());
    }

    #[test]
    fn an_ordinary_claude_credential_travels_in_the_profile_home() {
        assert_eq!(
            names(&profile_env_vars(
                "claude",
                false,
                "/p/claude-a".into(),
                Some(OAUTH)
            )),
            ["CLAUDE_CONFIG_DIR"]
        );
    }

    #[test]
    fn variables_a_previous_export_set_are_cleared() {
        let stale = |key: &str, system: bool, secret: &str, managed: bool| {
            let vars = profile_env_vars(key, system, "/p/home".into(), Some(secret));
            stale_env_vars(key, &vars, |_| managed)
        };
        assert_eq!(
            stale("claude", false, OAUTH, true),
            ["CLAUDE_CODE_OAUTH_TOKEN"]
        );
        assert!(stale("claude", false, LONG_LIVED, true).is_empty());
        // A system account names no home, so an earlier profile's has to go; the user's own stays.
        assert_eq!(
            stale("claude", true, LONG_LIVED, true),
            ["CLAUDE_CONFIG_DIR"]
        );
        assert!(stale("claude", true, LONG_LIVED, false).is_empty());
        assert_eq!(stale("codex", true, "{}", true), ["CODEX_HOME"]);
        // Names aas never exports are the user's own.
        assert!(stale("grok", false, r#"{"key":"k"}"#, true).is_empty());
        assert!(stale("zai", false, "k", true).is_empty());
        assert!(stale("agy", true, "{}", true).is_empty());
    }

    #[test]
    fn fish_values_survive_its_quoting() {
        assert_eq!(
            fmt_line(Shell::Fish, "A_KEY", "a\\b\"c$d`e'f"),
            r#"set -gx A_KEY 'a\\b"c$d`e\'f'"#
        );
    }

    #[test]
    fn unset_lines_follow_the_shell() {
        assert_eq!(fmt_unset(Shell::Posix, "A_KEY"), "unset A_KEY;");
        assert_eq!(fmt_unset(Shell::Fish, "A_KEY"), "set -e A_KEY; or true;");
        assert_eq!(fmt_unset(Shell::Powershell, "A_KEY"), "$env:A_KEY = $null");
    }

    #[test]
    fn grok_already_pairs_its_home_with_its_key() {
        assert_eq!(
            names(&profile_env_vars(
                "grok",
                false,
                "/p/grok-a".into(),
                Some(r#"{"key":"xai-test"}"#)
            )),
            ["GROK_HOME", "XAI_API_KEY"]
        );
    }
}
