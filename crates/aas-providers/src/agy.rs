//! Antigravity CLI (`agy`) adapter.
//!
//! agy keeps its Google OAuth token in `~/.gemini/antigravity-cli/antigravity-oauth-token` when
//! it stores credentials in a file (SSH sessions, WSL, or wherever the system keyring is out of
//! reach), as JSON:
//!
//! ```json
//! {"token":{"access_token":"…","token_type":"Bearer","refresh_token":"…","expiry":"…"},
//!  "auth_method":"consumer","id_token_email":"me@example.com"}
//! ```
//!
//! agy refreshes the access token itself and writes the result back to the same file, so AAS
//! stores the complete document and never rotates it. A profile home stands in for `$HOME` (agy
//! has no home variable of its own), which puts the stored credential exactly where an agy run
//! under that profile looks for it.

use crate::common::{set_active, store_account_secret};
use aas_core::naming::profile_home;
use aas_core::platform::{agy_token_path, AGY_HOME_ENV, REAL_HOME_ENV};
use aas_core::secure_store::{get_secret, write_restricted_file};
use aas_core::store::AccountStore;
use aas_core::usage::{Meter, Usage};
use serde_json::Value;
use std::path::Path;
use std::time::Duration;

/// Set on `agy` while it signs in for aas.
///
/// Outside SSH and WSL, agy may file a fresh sign-in in the system keyring, where aas cannot read
/// it back. agy stores credentials in its token file in an SSH session and then signs in with the
/// URL-and-code flow that needs no local browser, which is what a headless login wants anyway.
pub const LOGIN_FILE_STORAGE_ENV: (&str, &str) = ("SSH_CONNECTION", "aas-agy-login 0 localhost 0");

/// Set on every agy aas starts, so it keeps its credential in the profile's token file.
///
/// Otherwise agy on macOS reads and writes one login-keychain item (`gemini`/`antigravity`) that
/// every home shares, ahead of its token file: each profile would sign in as whichever account
/// last wrote it, and a profile cut off from the keychain makes macOS ask for one whenever agy
/// renews its token. With this set agy neither reads nor writes the keychain.
pub const FILE_TOKEN_STORAGE_ENV: (&str, &str) = ("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "true");

/// How long `agy usage` may take before the reading is abandoned.
const USAGE_TIMEOUT: Duration = Duration::from_secs(20);

fn read_system_auth() -> Option<String> {
    std::fs::read_to_string(agy_token_path())
        .ok()
        .filter(|raw| !raw.trim().is_empty())
}

/// Parse an agy token document, requiring the parts agy needs to authenticate.
pub(crate) fn validate_auth(raw: &str) -> anyhow::Result<Value> {
    let value: Value = serde_json::from_str(raw)
        .map_err(|error| anyhow::anyhow!("agy token is not valid JSON: {error}"))?;
    let token = value
        .get("token")
        .filter(|token| token.is_object())
        .ok_or_else(|| anyhow::anyhow!("agy token has no `token` object"))?;
    let has = |key: &str| {
        token
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|v| !v.is_empty())
    };
    if !has("refresh_token") && !has("access_token") {
        anyhow::bail!("agy token carries neither an access token nor a refresh token");
    }
    Ok(value)
}

/// Whether two token documents are the same sign-in. agy rewrites its token file whenever it
/// renews the access token, so two copies of one login drift apart byte for byte while their
/// refresh token stays the same.
pub(crate) fn same_login(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let refresh = |raw: &str| {
        let value: Value = serde_json::from_str(raw).ok()?;
        value
            .pointer("/token/refresh_token")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())
            .map(String::from)
    };
    matches!((refresh(a), refresh(b)), (Some(a), Some(b)) if a == b)
}

fn email_of(value: &Value) -> Option<String> {
    value
        .get("id_token_email")
        .and_then(Value::as_str)
        .filter(|email| !email.is_empty())
        .map(String::from)
}

fn method_of(value: &Value) -> Option<String> {
    value
        .get("auth_method")
        .and_then(Value::as_str)
        .filter(|method| !method.is_empty())
        .map(String::from)
}

fn write_system_auth(raw: &str) -> anyhow::Result<()> {
    validate_auth(raw)?;
    write_restricted_file(&agy_token_path(), raw)?;
    Ok(())
}

/// One quota window from `agy usage --json`, as a meter. agy reports what remains; a meter
/// records what is used.
fn bucket_meter(group: &str, bucket: &Value) -> Option<Meter> {
    let remaining = bucket.get("remaining_fraction")?.as_f64()?;
    let window = match bucket.get("window").and_then(Value::as_str) {
        Some("weekly") => "7d".to_string(),
        Some(window) if !window.is_empty() => window.to_string(),
        _ => bucket.get("id").and_then(Value::as_str)?.to_string(),
    };
    // Gemini is agy's own model group; any other group is named so its windows stay apart.
    let label = match group.split_whitespace().next() {
        None | Some("Gemini") => window,
        Some(first) => format!("{} {window}", first.to_lowercase()),
    };
    let reset_ms = bucket
        .get("reset_time")
        .and_then(Value::as_str)
        .and_then(|at| at.parse::<jiff::Timestamp>().ok())
        .map(|at| at.as_millisecond());
    let used = ((1.0 - remaining) * 100.0).clamp(0.0, 100.0);
    Some(Meter::new(label, used, reset_ms))
}

/// The meters in `agy usage --json` output.
pub(crate) fn parse_usage(stdout: &str) -> anyhow::Result<Vec<Meter>> {
    let value: Value = serde_json::from_str(stdout.trim())
        .map_err(|error| anyhow::anyhow!("unexpected `agy usage` output: {error}"))?;
    if let Some(status) = value.get("status").and_then(Value::as_str) {
        if status != "SUCCESS" {
            let detail = value
                .get("response")
                .or_else(|| value.get("error"))
                .and_then(Value::as_str)
                .unwrap_or(status);
            anyhow::bail!("{}", detail.trim());
        }
    }
    let groups = value
        .pointer("/command/data/groups")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("`agy usage` reported no quota groups"))?;
    let meters: Vec<Meter> = groups
        .iter()
        .flat_map(|group| {
            let name = group.get("name").and_then(Value::as_str).unwrap_or("");
            group
                .get("buckets")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(move |bucket| bucket_meter(name, bucket))
        })
        .collect();
    if meters.is_empty() {
        anyhow::bail!("`agy usage` reported no quota windows");
    }
    Ok(meters)
}

/// Lay out a profile home the way `aas exec` does before agy first runs in it.
///
/// agy creates whatever state it finds missing, and `aas exec` keeps what a profile already has
/// rather than replacing it with a link. A usage probe that ran in a bare profile would therefore
/// leave it with private settings and sessions for good.
fn prepare_home(account: &str, home: &Path) {
    let share = AccountStore::open_default()
        .get("agy", account)
        .ok()
        .flatten()
        .and_then(|record| record.share);
    aas_core::share::link_home_overlay("agy", home);
    aas_core::share::link_shared_state("agy", home, false, share.as_deref());
}

/// Run `agy usage --json` as the account whose profile is `home`.
///
/// agy reads its credential from `home` and refreshes it in place there, which keeps the stored
/// credential current as a side effect.
async fn run_usage(home: &Path) -> anyhow::Result<String> {
    let mut command = tokio::process::Command::new(aas_core::platform::native_agent_program("agy"));
    command
        .args(["usage", "--json"])
        .env(AGY_HOME_ENV, home)
        .env(REAL_HOME_ENV, aas_core::platform::home_dir())
        // A usage probe must not start a self-update in the background.
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
        .env(FILE_TOKEN_STORAGE_ENV.0, FILE_TOKEN_STORAGE_ENV.1)
        .env_remove("GEMINI_API_KEY")
        .env_remove("AGY_ADC_AUTH")
        .current_dir(home)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let output = tokio::time::timeout(USAGE_TIMEOUT, command.output())
        .await
        .map_err(|_| anyhow::anyhow!("`agy usage` timed out"))?
        .map_err(|error| anyhow::anyhow!("could not run agy: {error}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    if !output.status.success() || stdout.trim().is_empty() {
        // agy reports a failure as plain text even when asked for JSON, e.g. "Error: Please
        // sign in to view account usage."
        let stderr = String::from_utf8_lossy(&output.stderr);
        let line = stdout
            .lines()
            .chain(stderr.lines())
            .map(str::trim)
            .find(|line| !line.is_empty());
        match line {
            Some(line) => anyhow::bail!("{}", line.trim_start_matches("Error: ")),
            None => anyhow::bail!("`agy usage` printed nothing ({})", output.status),
        }
    }
    Ok(stdout)
}

pub(crate) async fn usage(account: &str) -> Usage {
    let Some(raw) = get_secret("agy", account) else {
        return Usage::error("agy", "No stored credential for this account.");
    };
    let headline = validate_auth(&raw)
        .ok()
        .and_then(|value| method_of(&value))
        .map(|method| format!("Antigravity ({method})"))
        .unwrap_or_else(|| "Antigravity".into());
    let home = profile_home("agy", account);
    prepare_home(account, &home);
    match run_usage(&home).await.and_then(|out| parse_usage(&out)) {
        Ok(meters) => Usage {
            headline,
            meters,
            ..Default::default()
        },
        Err(error) => Usage::error(headline, error.to_string()),
    }
}

pub(crate) async fn current_credential() -> Option<String> {
    read_system_auth()
}

pub(crate) async fn current_email() -> Option<String> {
    read_system_auth()
        .and_then(|raw| validate_auth(&raw).ok())
        .and_then(|value| email_of(&value))
}

pub(crate) async fn load_current(account: &str, label: Option<&str>) -> anyhow::Result<()> {
    let raw = read_system_auth().ok_or_else(|| {
        anyhow::anyhow!(
            "No agy token found at {}. agy keeps it there when it stores credentials in a file; \
             sign in with `aas login agy` instead, which always does.",
            agy_token_path().display()
        )
    })?;
    load_raw(account, label, &raw)
}

pub(crate) fn load_raw(account: &str, label: Option<&str>, raw: &str) -> anyhow::Result<()> {
    let value = validate_auth(raw)?;
    let method = method_of(&value);
    let label = label.or(method.as_deref());
    store_account_secret("agy", account, label, email_of(&value), raw)
}

pub(crate) fn load_raw_and_activate(account: &str, raw: &str) -> anyhow::Result<()> {
    load_raw(account, None, raw)?;
    set_active("agy", account)
}

pub(crate) async fn switch_to(account: &str) -> anyhow::Result<()> {
    let raw = get_secret("agy", account)
        .ok_or_else(|| anyhow::anyhow!("No stored credential for agy/{account}"))?;
    let previous = read_system_auth();
    write_system_auth(&raw)?;
    if let Err(error) = set_active("agy", account) {
        let rollback = match previous {
            Some(previous) => write_restricted_file(&agy_token_path(), &previous),
            None => match std::fs::remove_file(agy_token_path()) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            },
        };
        anyhow::bail!("could not update active agy marker: {error}; native rollback={rollback:?}");
    }
    Ok(())
}

pub(crate) async fn clear_current() -> anyhow::Result<()> {
    match std::fs::remove_file(agy_token_path()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = r#"{"token":{"access_token":"ya29.x","token_type":"Bearer","refresh_token":"1//r","expiry":"2026-12-08T17:47:22.640429+09:00","expires_in":3599},"auth_method":"consumer","id_token_email":"me@example.com"}"#;

    #[test]
    fn reads_email_and_method_from_the_token() {
        let value = validate_auth(TOKEN).unwrap();
        assert_eq!(email_of(&value).as_deref(), Some("me@example.com"));
        assert_eq!(method_of(&value).as_deref(), Some("consumer"));
    }

    #[test]
    fn a_renewed_token_is_the_same_login() {
        let renewed = TOKEN.replace("ya29.x", "ya29.y");
        assert!(same_login(TOKEN, &renewed));
        let other = TOKEN.replace("1//r", "1//s");
        assert!(!same_login(TOKEN, &other));
        assert!(!same_login(
            r#"{"token":{"access_token":"a"}}"#,
            r#"{"token":{"access_token":"b"}}"#
        ));
    }

    #[test]
    fn rejects_documents_agy_could_not_sign_in_with() {
        assert!(validate_auth("not json").is_err());
        assert!(validate_auth("{}").is_err());
        assert!(validate_auth(r#"{"token":{"token_type":"Bearer"}}"#).is_err());
        assert!(validate_auth(r#"{"token":{"refresh_token":"1//r"}}"#).is_ok());
    }

    #[test]
    fn usage_json_becomes_used_percent_meters() {
        let out = r#"{"conversation_id":"","status":"SUCCESS","response":"…","command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"id":"gemini-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0.6372461318969727,"reset_time":"2026-12-13T16:22:35Z"},{"id":"gemini-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":1,"reset_time":"2026-12-08T12:59:16Z"}]},{"name":"Claude Models","buckets":[{"id":"claude-5h","window":"5h","remaining_fraction":0.25}]}]}}}"#;
        let meters = parse_usage(out).unwrap();
        assert_eq!(meters.len(), 3);
        assert_eq!(meters[0].label, "7d");
        assert!((meters[0].used_pct - 36.275).abs() < 0.01);
        assert_eq!(
            meters[0].reset_ms,
            Some(
                "2026-12-13T16:22:35Z"
                    .parse::<jiff::Timestamp>()
                    .unwrap()
                    .as_millisecond()
            )
        );
        assert_eq!(meters[1].label, "5h");
        assert_eq!(meters[1].used_pct, 0.0);
        assert_eq!(meters[2].label, "claude 5h");
        assert_eq!(meters[2].used_pct, 75.0);
        assert_eq!(meters[2].reset_ms, None);
    }

    #[test]
    fn a_failed_usage_reading_says_why() {
        let out = r#"{"status":"ERROR","response":"Please sign in to view account usage."}"#;
        let error = parse_usage(out).unwrap_err().to_string();
        assert!(error.contains("sign in"), "{error}");
        assert!(parse_usage("Error: plain text").is_err());
    }
}
